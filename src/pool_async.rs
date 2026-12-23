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
use super::worker::Pending;

/// Como o pool abre uma conexao; trocavel nos testes.
pub(crate) type Connector = Arc<dyn Fn(&str) -> Pending<'static, Result<ConnectionAsync, Error>> + Send + Sync>;

/// Pool de conexoes assincronas.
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
    /// Quem espera vaga, por ordem de chegada. So ha alguem aqui com todas ocupadas.
    waiting: VecDeque<Arc<Waiter>>,
    invalidate_version: u64,
    closed: bool,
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
        Self::with_connector(conn_string, options, Arc::new(ConnectionAsync::connect))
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
            for _ in 0..pool.options.min_size.min(pool.options.max_size) {
                let conn = (pool.connector)(&pool.conn_string).await?;
                lock(&pool.state).available.push_back(Idle { conn, created_at: Instant::now(), version: 0 });
            }
            Ok(pool)
        })
    }

    /// Uma conexao: a primeira parada que ainda sirva, ou uma nova. Com todas emprestadas, espera a
    /// vez, por ordem de chegada, ate `acquire_timeout` ([`Error::PoolTimeout`]).
    ///
    /// Pode ser largada em qualquer ponto: a vaga passa para o proximo.
    pub fn get(self: &Arc<Self>) -> Pending<'static, Result<PoolGuardAsync, Error>> {
        let pool = self.clone();
        Pending::new(async move {
            let mut permit = pool.permit()?.await?;
            loop {
                let Some(idle) = pool.take_idle()? else { break };
                let mut guard = PoolGuardAsync::new(idle, permit);
                if !pool.options.validate || guard.ping().await {
                    return Ok(guard);
                }
                (_, permit) = guard.split();
            }
            let version = lock(&pool.state).invalidate_version;
            let conn = (pool.connector)(&pool.conn_string).await?;
            Ok(PoolGuardAsync::new(Idle { conn, created_at: Instant::now(), version }, permit))
        })
    }

    /// Entra na fila das vagas, ou ja ocupa uma.
    fn permit(self: &Arc<Self>) -> Result<Turn, Error> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(closed());
        }
        let free = state.in_use < self.options.max_size;
        let waiter = Arc::new(Waiter(Mutex::new(if free { Place::Granted } else { Place::Waiting(None) })));
        if free {
            state.in_use += 1;
            return Ok(Turn { pool: self.clone(), waiter, _alarm: None });
        }
        state.waiting.push_back(waiter.clone());
        drop(state);
        let late = waiter.clone();
        let timeout = Duration::from_secs(self.options.acquire_timeout);
        let alarm = Instant::now().checked_add(timeout).map(|when| {
            timer::at(when, move || {
                late.settle(Place::TimedOut);
            })
        });
        Ok(Turn { pool: self.clone(), waiter, _alarm: alarm })
    }

    /// Uma vaga ficou livre: passa direto para o primeiro que ainda espera.
    fn release(&self) {
        let mut state = lock(&self.state);
        while let Some(waiter) = state.waiting.pop_front() {
            if waiter.settle(Place::Granted) {
                return;
            }
        }
        state.in_use -= 1;
    }

    /// Tira uma conexao parada, soltando as que nao servem mais.
    fn take_idle(&self) -> Result<Option<Idle>, Error> {
        let mut useless = Vec::new(); // soltas depois da trava
        let mut state = lock(&self.state);
        if state.closed {
            return Err(closed());
        }
        while let Some(idle) = state.available.pop_front() {
            if self.is_valid(&idle, state.invalidate_version) {
                drop(state);
                return Ok(Some(idle));
            }
            useless.push(idle);
        }
        drop(state);
        Ok(None)
    }

    fn is_valid(&self, idle: &Idle, current_version: u64) -> bool {
        let lifetime = Duration::from_secs(self.options.connection_lifetime);
        !idle.conn.is_broken()
            && (lifetime.is_zero() || idle.created_at.elapsed() <= lifetime)
            && idle.version >= current_version
    }

    /// Conexao ja limpa de volta; a vaga dela ainda esta contada.
    fn give_back(&self, idle: Idle) {
        let mut state = lock(&self.state);
        if !state.closed && self.is_valid(&idle, state.invalidate_version) {
            state.available.push_back(idle);
            return;
        }
        drop(state);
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

    /// Fecha o pool: quem espera e quem pedir depois recebe [`Error::PoolError`].
    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        let cleared = std::mem::take(&mut state.available);
        let waiting = std::mem::take(&mut state.waiting);
        drop(state);
        drop(cleared);
        for waiter in waiting {
            waiter.settle(Place::Closed);
        }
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
        // Mudando de maos, uma conexao parada e a vaga de quem vai pega-la contam as duas.
        (state.available.len() + state.in_use).min(self.options.max_size)
    }
}

/// Uma vaga ocupada. Solta por qualquer caminho, passa para o proximo da fila.
struct Permit(Arc<ConnectionPoolAsync>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct Waiter(Mutex<Place>);

enum Place {
    Waiting(Option<Waker>),
    Granted,
    TimedOut,
    Closed,
    /// Vaga retirada, ou quem esperava desistiu.
    Gone,
}

impl Waiter {
    /// Resolve a espera; `false` = ja estava resolvida.
    fn settle(&self, place: Place) -> bool {
        let mut current = lock(&self.0);
        let Place::Waiting(waker) = &mut *current else { return false };
        let waker = waker.take();
        *current = place;
        drop(current);
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }
}

/// A espera por uma vaga.
struct Turn {
    pool: Arc<ConnectionPoolAsync>,
    waiter: Arc<Waiter>,
    _alarm: Option<Alarm>,
}

impl Future for Turn {
    type Output = Result<Permit, Error>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut place = lock(&self.waiter.0);
        match std::mem::replace(&mut *place, Place::Gone) {
            Place::Waiting(_) => {
                *place = Place::Waiting(Some(context.waker().clone()));
                Poll::Pending
            }
            Place::Granted => Poll::Ready(Ok(Permit(self.pool.clone()))),
            Place::TimedOut => Poll::Ready(Err(Error::PoolTimeout)),
            Place::Closed | Place::Gone => Poll::Ready(Err(closed())),
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let place = std::mem::replace(&mut *lock(&self.waiter.0), Place::Gone);
        match place {
            // Atendido e largado antes de retirar: a vaga segue adiante.
            Place::Granted => self.pool.release(),
            Place::Waiting(_) | Place::TimedOut => {
                lock(&self.pool.state).waiting.retain(|other| !Arc::ptr_eq(other, &self.waiter));
            }
            Place::Closed | Place::Gone => {}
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
        let Some((idle, permit)) = self.0.take() else { return };
        // Se a thread ja acabou, o pedido volta e e solto: a conexao vai embora e a vaga tambem.
        idle.conn.handle.clone().later(move |worker| {
            if worker.reset() {
                permit.0.give_back(idle);
            }
            drop(permit);
        });
    }
}
