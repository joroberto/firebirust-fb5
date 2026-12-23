//! Pool de [`ConnectionAsync`], com as regras do [`ConnectionPool`] e sem bloquear o runtime.

use std::collections::VecDeque;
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
}

struct PoolState {
    available: VecDeque<Idle>,
    /// Vagas ocupadas: conexoes emprestadas, sendo abertas ou sendo limpas.
    in_use: usize,
    /// Quem espera vaga, por ordem de chegada. So ha alguem aqui com todas ocupadas, e quem esta
    /// aqui ainda nao foi atendido: a resposta e dada ao tirar da fila, na mesma trava.
    waiting: VecDeque<Arc<Waiter>>,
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
            state: Mutex::new(PoolState {
                available: VecDeque::new(),
                in_use: 0,
                waiting: VecDeque::new(),
                invalidate_version: 0,
                closed: false,
            }),
        });
        Pending::new(async move {
            // As vagas so voltam no fim: devolvida antes, a conexao viria junto com a vaga seguinte.
            let mut ready = Vec::new();
            for _ in 0..pool.options.min_size.min(pool.options.max_size) {
                let permit = pool.permit()?.await?;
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
        Pending::new(async move {
            let mut permit = pool.permit()?.await?;
            while let Some(idle) = permit.idle.take() {
                let mut guard = PoolGuardAsync::new(idle, permit);
                if !pool.options.validate || guard.ping().await {
                    return pool.unless_closed(guard);
                }
                (_, permit) = guard.split();
                let mut useless = Vec::new(); // soltas depois da trava
                permit.idle = pool.next_idle(&mut lock(&pool.state), &mut useless);
            }
            let guard = pool.open(permit).await?;
            pool.unless_closed(guard)
        })
    }

    /// Fechado enquanto a conexao era aberta ou conferida: ela nao e entregue.
    fn unless_closed(&self, guard: PoolGuardAsync) -> Result<PoolGuardAsync, Error> {
        if lock(&self.state).closed { Err(closed()) } else { Ok(guard) }
    }

    /// Abre uma conexao na vaga `permit`, que so fica livre quando a abertura termina.
    fn open(&self, permit: Permit) -> Pending<'static, Result<PoolGuardAsync, Error>> {
        let version = lock(&self.state).invalidate_version;
        let seat = move |conn| PoolGuardAsync::new(Idle { conn, created_at: Instant::now(), version }, permit);
        (self.connector)(&self.conn_string, Box::new(seat))
    }

    /// Entra na fila das vagas, ou ja ocupa uma, com uma conexao parada se houver.
    fn permit(self: &Arc<Self>) -> Result<Turn, Error> {
        let mut useless = Vec::new(); // soltas depois da trava
        let mut state = lock(&self.state);
        if state.closed {
            return Err(closed());
        }
        let turn = |place| Turn { pool: self.clone(), waiter: Arc::new(Waiter(Mutex::new(place))), alarm: None };
        if state.in_use < self.options.max_size {
            state.in_use += 1;
            return Ok(turn(Place::Granted(self.next_idle(&mut state, &mut useless))));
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

    /// Tira a primeira conexao parada que ainda sirva; as outras vao para `useless`.
    fn next_idle(&self, state: &mut PoolState, useless: &mut Vec<Idle>) -> Option<Idle> {
        while let Some(idle) = state.available.pop_front() {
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

    /// Fecha o pool: quem espera e quem pedir depois recebe [`Error::PoolError`], e quem esta abrindo
    /// uma conexao, assim que ela responder.
    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        let cleared = std::mem::take(&mut state.available);
        let waiting = std::mem::take(&mut state.waiting);
        let wakers: Vec<_> = waiting.iter().map(|waiter| waiter.settle(Place::Closed)).collect();
        drop(state);
        drop(cleared);
        wakers.into_iter().for_each(wake);
    }

    #[cfg(test)]
    pub(crate) fn test_waiting(&self) -> usize {
        lock(&self.state).waiting.len()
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
    Closed,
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
            Place::Waiting(_) | Place::Closed | Place::Gone => Poll::Ready(Err(closed())),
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
