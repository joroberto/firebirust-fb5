//! Pool de [`ConnectionAsync`], com as regras do [`ConnectionPool`] e sem bloquear o runtime.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use super::connection_async::ConnectionAsync;
use super::error::Error;
use super::pool::{ConnectionPool, PoolOptions};
use super::timer::{self, Alarm};
use super::worker::{Pending, Worker, wake};

/// Poe a conexao recem-aberta na vaga dela. Se quem a pediu desistiu, a guarda e solta e a conexao
/// fica para o proximo.
pub(crate) type Seat = Box<dyn FnOnce(ConnectionAsync) -> PoolGuardAsync + Send>;
/// Como o pool abre uma conexao; trocavel nos testes.
pub(crate) type Connector = Arc<dyn Fn(&str, Seat) -> Pending<'static, Result<PoolGuardAsync, Error>> + Send + Sync>;

/// Pool de conexoes assincronas.
///
/// `max_size` limita as conexoes abertas ou sendo abertas. Uma descartada ainda pode levar um
/// instante para desligar do servidor depois que outra ja ocupa a vaga dela.
///
/// ```no_run
/// # use firebirust::{ConnectionPoolAsync, Error, PoolOptions};
/// # async fn exemplo() -> Result<(), Error> {
/// let options = PoolOptions::new().max_size(10).acquire_timeout(5);
/// let pool = ConnectionPoolAsync::new("firebird://user:pass@host/database", options).await?;
/// let mut conn = pool.get().await?;
/// conn.execute("INSERT INTO T (ID) VALUES (?)", (1,)).await?;
/// # Ok(())
/// # } // a conexao volta ao pool aqui
/// ```
pub struct ConnectionPoolAsync {
    conn_string: String,
    options: PoolOptions,
    connector: Connector,
    state: Mutex<PoolState>,
    /// Fecha o pool no fim do proximo `poll`, antes da entrega.
    #[cfg(test)]
    close_during_poll: std::sync::atomic::AtomicBool,
}

struct PoolState {
    available: VecDeque<Idle>,
    /// Vagas ocupadas: conexoes emprestadas, sendo abertas ou sendo limpas.
    in_use: usize,
    /// Quem espera vaga, por ordem de chegada. So ha alguem aqui com todas ocupadas, e quem esta
    /// aqui ainda nao foi atendido: a resposta e dada ao tirar da fila, na mesma trava. Vazia com o
    /// pool fechado.
    waiting: VecDeque<Arc<Waiter>>,
    /// Quem avisar quando o pool fechar: cada `get` em curso, por ordem de chegada.
    getting: BTreeMap<u64, Waker>,
    last_get: u64,
    invalidate_version: u64,
    closed: bool,
}

impl PoolState {
    /// Tira `waiter` da fila; `false` = ja tinha saido.
    fn leave(&mut self, waiter: &Arc<Waiter>) -> bool {
        let found = self.waiting.iter().position(|other| Arc::ptr_eq(other, waiter));
        found.and_then(|index| self.waiting.remove(index)).is_some()
    }
}

struct Idle {
    conn: ConnectionAsync,
    /// Quando a conexao foi ABERTA (a devolucao nao o renova).
    created_at: Instant,
    /// Versao de invalidacao vigente quando foi aberta.
    version: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn closed() -> Error {
    Error::PoolError("Pool is closed".to_string())
}

impl ConnectionPoolAsync {
    /// Abre as `min_size` conexoes iniciais.
    pub fn new(conn_string: &str, options: PoolOptions) -> Pending<'static, Result<Arc<Self>, Error>> {
        Self::with_connector(conn_string, options, Arc::new(|url, seat| ConnectionAsync::open(url, false, seat)))
    }

    pub(crate) fn with_connector(
        conn_string: &str,
        options: PoolOptions,
        connector: Connector,
    ) -> Pending<'static, Result<Arc<Self>, Error>> {
        let pool = Arc::new(Self {
            conn_string: conn_string.to_string(),
            options,
            connector,
            #[cfg(test)]
            close_during_poll: Default::default(),
            state: Mutex::new(PoolState {
                available: VecDeque::new(),
                in_use: 0,
                waiting: VecDeque::new(),
                getting: BTreeMap::new(),
                last_get: 0,
                invalidate_version: 0,
                closed: false,
            }),
        });
        Pending::new(async move {
            // As vagas so voltam no fim: devolvida antes, a conexao viria junto com a vaga seguinte.
            let mut ready = Vec::new();
            for _ in 0..pool.options.min_size.min(pool.options.max_size) {
                let permit = pool.permit().await?;
                ready.push(pool.open(permit).await?.split());
            }
            for (idle, mut permit) in ready {
                permit.idle = Some(idle);
                drop(permit);
            }
            Ok(pool)
        })
    }

    /// Uma conexao: a primeira parada que ainda sirva, ou uma nova. Com todas emprestadas, espera a
    /// vez, por ordem de chegada, ate `acquire_timeout` ([`Error::PoolTimeout`]).
    ///
    /// Pode ser largada em qualquer ponto: a vaga passa para o proximo. Uma conexao que ja estava
    /// sendo aberta termina de abrir, na vaga dela, e fica no pool.
    pub fn get(self: &Arc<Self>) -> Pending<'static, Result<PoolGuardAsync, Error>> {
        let pool = self.clone();
        let work = Pending::new(async move {
            let mut permit = pool.permit().await?;
            loop {
                // A que veio com a vaga pode ter sido invalidada, ou vencido, antes de chegar aqui.
                let mut useless = Vec::new(); // soltas depois da trava
                let idle = pool.next_idle(permit.idle.take(), &mut lock(&pool.state), &mut useless);
                drop(useless);
                let Some(idle) = idle else { return pool.open(permit).await };
                let mut guard = PoolGuardAsync::new(idle, permit);
                if !pool.options.validate || guard.ping().await {
                    return Ok(guard);
                }
                (_, permit) = guard.split();
            }
        });
        let mut state = lock(&self.state);
        state.last_get += 1;
        let getting = Getting { pool: self.clone(), id: state.last_get, work: Some(work) };
        drop(state);
        Pending::new(getting)
    }

    /// Abre uma conexao na vaga `permit`, que so fica livre quando a abertura termina.
    fn open(&self, permit: Permit) -> Pending<'static, Result<PoolGuardAsync, Error>> {
        let state = lock(&self.state);
        if state.closed {
            drop(state);
            return Pending::new(async { Err(closed()) });
        }
        let version = state.invalidate_version;
        drop(state);
        let seat = move |conn| PoolGuardAsync::new(Idle { conn, created_at: Instant::now(), version }, permit);
        (self.connector)(&self.conn_string, Box::new(seat))
    }

    /// Entra na fila das vagas, ou ja ocupa uma, com uma conexao parada se houver.
    async fn permit(self: &Arc<Self>) -> Result<Permit, Error> {
        self.turn()?.await
    }

    fn turn(self: &Arc<Self>) -> Result<Turn, Error> {
        let mut useless = Vec::new(); // soltas depois da trava
        let mut state = lock(&self.state);
        if state.closed {
            return Err(closed());
        }
        let turn = |place| Turn { pool: self.clone(), waiter: Arc::new(Waiter(Mutex::new(place))), alarm: None };
        if state.in_use < self.options.max_size {
            state.in_use += 1;
            return Ok(turn(Place::Granted(self.next_idle(None, &mut state, &mut useless))));
        }
        let mut turn = turn(Place::Waiting(None));
        state.waiting.push_back(turn.waiter.clone());
        drop(state);
        // Sem `when`, o prazo e tao longe que nunca vence.
        if let Some(when) = Instant::now().checked_add(Duration::from_secs(self.options.acquire_timeout)) {
            let (pool, waiter) = (Arc::downgrade(self), turn.waiter.clone());
            turn.alarm = Some(timer::at(when, move || {
                if let Some(pool) = pool.upgrade() {
                    pool.expire(&waiter);
                }
            })?);
        }
        Ok(turn)
    }

    fn expire(&self, waiter: &Arc<Waiter>) {
        let mut state = lock(&self.state);
        let waker = if state.leave(waiter) { waiter.settle(Place::TimedOut) } else { None };
        drop(state);
        wake(waker);
    }

    /// Uma vaga ficou livre, com a conexao `idle` ja limpa se ela ainda existe: passam direto para o
    /// primeiro que espera, ou a conexao fica parada.
    fn release(&self, idle: Option<Idle>) {
        let mut state = lock(&self.state);
        let version = state.invalidate_version;
        let (idle, _useless) = match idle {
            Some(idle) if state.closed || !self.is_valid(&idle, version) => (None, Some(idle)),
            idle => (idle, None),
        };
        let waker = match state.waiting.pop_front() {
            Some(waiter) => waiter.settle(Place::Granted(idle)),
            None => {
                state.in_use -= 1;
                state.available.extend(idle);
                None
            }
        };
        drop(state);
        wake(waker);
    }

    /// A primeira conexao que ainda sirva, entre `first` e as paradas; as outras vao para `useless`.
    fn next_idle(&self, mut first: Option<Idle>, state: &mut PoolState, useless: &mut Vec<Idle>) -> Option<Idle> {
        while let Some(idle) = first.take().or_else(|| state.available.pop_front()) {
            if self.is_valid(&idle, state.invalidate_version) {
                return Some(idle);
            }
            useless.push(idle);
        }
        None
    }

    fn is_valid(&self, idle: &Idle, current_version: u64) -> bool {
        let lifetime = Duration::from_secs(self.options.connection_lifetime);
        !idle.conn.is_broken()
            && (lifetime.is_zero() || idle.created_at.elapsed() <= lifetime)
            && idle.version >= current_version
    }

    /// As conexoes paradas saem; as emprestadas sao descartadas ao voltar.
    pub fn invalidate(&self) {
        lock(&self.state).invalidate_version += 1;
    }

    /// Solta as conexoes paradas e invalida as emprestadas.
    pub fn clear(&self) {
        let mut state = lock(&self.state);
        state.invalidate_version += 1;
        let cleared = std::mem::take(&mut state.available);
        drop(state);
        drop(cleared);
    }

    /// Fecha o pool: todo `get` em curso, esteja esperando a vez, abrindo ou conferindo uma conexao,
    /// e todo pedido depois recebem [`Error::PoolError`] na hora. As emprestadas sao fechadas ao
    /// voltar.
    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        let cleared = std::mem::take(&mut state.available);
        // Sai inteira aqui: a vaga devolvida no meio do fechamento passaria de um em um por ela.
        let waiting = std::mem::take(&mut state.waiting);
        let getting = std::mem::take(&mut state.getting);
        drop(state);
        drop((cleared, waiting));
        getting.into_values().for_each(|waker| wake(Some(waker)));
    }

    #[cfg(test)]
    pub(crate) fn test_waiting(&self) -> usize {
        lock(&self.state).waiting.len()
    }

    #[cfg(test)]
    pub(crate) fn test_close_during_next_poll(&self) {
        self.close_during_poll.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn test_getting(&self) -> usize {
        lock(&self.state).getting.len()
    }

    /// Get the current number of available connections
    pub fn available_count(&self) -> usize {
        lock(&self.state).available.len()
    }

    /// Conexoes emprestadas, sendo abertas ou sendo limpas depois da devolucao.
    pub fn in_use_count(&self) -> usize {
        lock(&self.state).in_use
    }

    /// Get the total number of connections (available + in use)
    pub fn total_count(&self) -> usize {
        let state = lock(&self.state);
        state.available.len() + state.in_use
    }
}

/// Um [`get`](ConnectionPoolAsync::get) em curso, que o fechamento do pool encerra onde estiver.
struct Getting {
    pool: Arc<ConnectionPoolAsync>,
    id: u64,
    /// `None` = encerrado pelo fechamento do pool.
    work: Option<Pending<'static, Result<PoolGuardAsync, Error>>>,
}

impl Future for Getting {
    type Output = Result<PoolGuardAsync, Error>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        // Copiar e soltar um aviso tambem roda codigo do runtime: fora da trava.
        let waker = context.waker().clone();
        let mut state = lock(&self.pool.state);
        let is_closed = state.closed;
        let _unused = if is_closed { Some(waker) } else { state.getting.insert(self.id, waker) };
        drop(state);
        if is_closed {
            self.work = None;
        }
        let Some(work) = &mut self.work else { return Poll::Ready(Err(closed())) };
        let polled = Pin::new(work).poll(context);
        #[cfg(test)]
        if self.pool.close_during_poll.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.pool.close();
        }
        match polled {
            // fechado durante este `poll`
            Poll::Ready(Ok(_)) if lock(&self.pool.state).closed => Poll::Ready(Err(closed())),
            polled => polled,
        }
    }
}

impl Drop for Getting {
    fn drop(&mut self) {
        let _waker = lock(&self.pool.state).getting.remove(&self.id); // solto depois da trava
    }
}

/// Uma vaga ocupada. Solta por qualquer caminho, passa para o proximo da fila.
struct Permit {
    pool: Arc<ConnectionPoolAsync>,
    /// Conexao que veio com a vaga, ou que volta com ela.
    idle: Option<Idle>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.pool.release(self.idle.take());
    }
}

struct Waiter(Mutex<Place>);

enum Place {
    Waiting(Option<Waker>),
    Granted(Option<Idle>),
    TimedOut,
    /// Vaga retirada, ou quem esperava desistiu.
    Gone,
}

impl Waiter {
    /// Resolve a espera de quem acaba de sair da fila, ainda com a trava do pool. Devolve quem
    /// acordar depois dela.
    fn settle(&self, place: Place) -> Option<Waker> {
        match std::mem::replace(&mut *lock(&self.0), place) {
            Place::Waiting(waker) => waker,
            _ => None,
        }
    }
}

/// A espera por uma vaga.
struct Turn {
    pool: Arc<ConnectionPoolAsync>,
    waiter: Arc<Waiter>,
    alarm: Option<Alarm>,
}

impl Future for Turn {
    type Output = Result<Permit, Error>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        // Copiar e soltar um aviso tambem roda codigo do runtime: fora da trava.
        let waker = context.waker().clone();
        let mut place = lock(&self.waiter.0);
        let settled = match std::mem::replace(&mut *place, Place::Gone) {
            Place::Waiting(_previous) => {
                *place = Place::Waiting(Some(waker));
                drop(place);
                return Poll::Pending;
            }
            settled => settled,
        };
        drop(place);
        self.alarm = None;
        match settled {
            Place::Granted(idle) => Poll::Ready(Ok(Permit { pool: self.pool.clone(), idle })),
            Place::TimedOut => Poll::Ready(Err(Error::PoolTimeout)),
            Place::Waiting(_) | Place::Gone => Poll::Ready(Err(closed())), // so se for retirada duas vezes
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        lock(&self.pool.state).leave(&self.waiter);
        // Fora da fila, ninguem mais o altera.
        let place = std::mem::replace(&mut *lock(&self.waiter.0), Place::Gone);
        if let Place::Granted(idle) = place {
            // Atendido e largado antes de retirar: a vaga segue adiante.
            drop(Permit { pool: self.pool.clone(), idle });
        }
    }
}

/// Conexao emprestada de um [`ConnectionPoolAsync`]. Soltar volta na hora: o que ficou aberto e
/// desfeito na thread da conexao, que so entao fica disponivel para outro.
pub struct PoolGuardAsync(Option<(Idle, Permit)>);

impl PoolGuardAsync {
    fn new(idle: Idle, permit: Permit) -> Self {
        PoolGuardAsync(Some((idle, permit)))
    }

    fn split(mut self) -> (Idle, Permit) {
        self.0.take().expect("so `split` e `drop` a retiram")
    }

    /// Get a mutable reference to the underlying connection
    pub fn connection(&mut self) -> &mut ConnectionAsync {
        self
    }

    /// Fica com a conexao; o pool pode abrir outra no lugar.
    pub fn take(self) -> ConnectionAsync {
        self.split().0.conn
    }

    async fn ping(&mut self) -> bool {
        self.handle.call(|worker| ConnectionPool::ping(&mut worker.conn)).await.unwrap_or(false)
    }
}

impl std::ops::Deref for PoolGuardAsync {
    type Target = ConnectionAsync;
    fn deref(&self) -> &ConnectionAsync {
        &self.0.as_ref().expect("so `split` e `drop` a retiram").0.conn
    }
}

impl std::ops::DerefMut for PoolGuardAsync {
    fn deref_mut(&mut self) -> &mut ConnectionAsync {
        &mut self.0.as_mut().expect("so `split` e `drop` a retiram").0.conn
    }
}

impl Drop for PoolGuardAsync {
    fn drop(&mut self) {
        let Some((idle, mut permit)) = self.0.take() else { return };
        // Se a thread ja acabou, o pedido volta e e solto: a conexao vai embora e a vaga tambem.
        idle.conn.handle.clone().later(Worker::reset, move |usable| {
            permit.idle = usable.then_some(idle);
            drop(permit);
        });
    }
}
