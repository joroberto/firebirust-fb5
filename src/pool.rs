// MIT License
//
// Copyright (c) 2021 Hajime Nakagami<nakagami@gmail.com>
// Copyright (c) 2026 Roberto (Connection Pool implementation)
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Connection Pool for firebirust
//!
//! This module provides a thread-safe connection pool implementation inspired by
//! IBDAC 10.1's TIBCConnectionPool. It supports:
//!
//! - Configurable min/max pool size
//! - Connection lifetime management
//! - Optional connection validation
//! - Version-based invalidation (lock-free design)
//! - RAII-based automatic connection return via PoolGuard
//!
//! # Example
//!
//! ```ignore
//! use firebirust::{ConnectionPool, PoolOptions};
//!
//! let options = PoolOptions {
//!     min_size: 2,
//!     max_size: 10,
//!     connection_lifetime: 3600, // 1 hour
//!     validate: true,
//!     acquire_timeout: 30,
//! };
//!
//! let pool = ConnectionPool::new("firebird://user:pass@host/database", options)?;
//!
//! // Get a connection from the pool
//! let mut guard = pool.get()?;
//! let conn = guard.connection();
//!
//! // Use the connection...
//! let mut stmt = conn.prepare("SELECT * FROM users")?;
//!
//! // Connection is automatically returned to pool when guard is dropped
//! ```

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::connection::Connection;
use super::error::Error;

/// Options for configuring the connection pool
#[derive(Debug, Clone)]
pub struct PoolOptions {
    /// Minimum number of connections to maintain in the pool (default: 0)
    pub min_size: usize,
    /// Maximum number of connections allowed (default: 10)
    pub max_size: usize,
    /// Maximum lifetime of a connection in seconds (0 = unlimited, default: 0)
    pub connection_lifetime: u64,
    /// Validate connections before returning them from the pool (default: false)
    pub validate: bool,
    /// Timeout in seconds when waiting for a connection (default: 30)
    pub acquire_timeout: u64,
}

impl Default for PoolOptions {
    fn default() -> Self {
        Self {
            min_size: 0,
            max_size: 10,
            connection_lifetime: 0,
            validate: false,
            acquire_timeout: 30,
        }
    }
}

impl PoolOptions {
    /// Create new pool options with default values
    pub fn new() -> Self {
        Self::default()
    }

    /// Set minimum pool size
    pub fn min_size(mut self, size: usize) -> Self {
        self.min_size = size;
        self
    }

    /// Set maximum pool size
    pub fn max_size(mut self, size: usize) -> Self {
        self.max_size = size;
        self
    }

    /// Set connection lifetime in seconds (0 = unlimited)
    pub fn connection_lifetime(mut self, seconds: u64) -> Self {
        self.connection_lifetime = seconds;
        self
    }

    /// Enable or disable connection validation
    pub fn validate(mut self, validate: bool) -> Self {
        self.validate = validate;
        self
    }

    /// Set acquire timeout in seconds
    pub fn acquire_timeout(mut self, seconds: u64) -> Self {
        self.acquire_timeout = seconds;
        self
    }
}

/// Como o pool abre uma conexao (o padrao e `Connection::connect`); trocavel nos testes.
type Connector = Arc<dyn Fn(&str) -> Result<Connection, Error> + Send + Sync>;

/// Internal struct representing a pooled connection with metadata
struct PooledConnection {
    conn: Connection,
    /// Instante em que a conexao foi ABERTA (a devolucao nao o renova).
    created_at: Instant,
    /// Versao de invalidacao vigente quando a conexao foi aberta.
    version: u64,
}

/// Internal state of the connection pool
struct PoolState {
    /// Queue of available connections (FIFO)
    available: VecDeque<PooledConnection>,
    /// Conexoes emprestadas + vagas reservadas para conexoes sendo abertas (nunca passa de max_size)
    in_use: usize,
    /// Version counter for invalidation (incremented on invalidate())
    invalidate_version: u64,
    /// Flag indicating if pool is closed
    closed: bool,
}

/// Thread-safe connection pool for Firebird databases
///
/// The pool manages a collection of database connections, providing
/// efficient reuse of connections across multiple threads.
pub struct ConnectionPool {
    conn_string: String,
    options: PoolOptions,
    state: Mutex<PoolState>,
    /// Condition variable signaled when a connection becomes available
    available_cond: Condvar,
    connector: Connector,
}

impl ConnectionPool {
    /// Create a new connection pool
    ///
    /// # Arguments
    ///
    /// * `conn_string` - Firebird connection string (e.g., "firebird://user:pass@host/database")
    /// * `options` - Pool configuration options
    ///
    /// # Returns
    ///
    /// An Arc-wrapped ConnectionPool ready for use across threads
    pub fn new(conn_string: &str, options: PoolOptions) -> Result<Arc<Self>, Error> {
        Self::with_connector(conn_string, options, Arc::new(|s: &str| Connection::connect(s)))
    }

    pub(crate) fn with_connector(
        conn_string: &str,
        options: PoolOptions,
        connector: Connector,
    ) -> Result<Arc<Self>, Error> {
        let pool = Arc::new(Self {
            conn_string: conn_string.to_string(),
            options: options.clone(),
            state: Mutex::new(PoolState {
                available: VecDeque::with_capacity(options.max_size),
                in_use: 0,
                invalidate_version: 0,
                closed: false,
            }),
            available_cond: Condvar::new(),
            connector,
        });

        // Pre-create minimum connections
        for _ in 0..options.min_size {
            let conn = (pool.connector)(&pool.conn_string)?;
            let mut state = pool.state.lock().unwrap();
            let version = state.invalidate_version;
            state.available.push_back(PooledConnection {
                conn,
                created_at: Instant::now(),
                version,
            });
        }

        Ok(pool)
    }

    fn guard(self: &Arc<Self>, conn: Connection, created_at: Instant, version: u64) -> PoolGuard {
        PoolGuard {
            pool: Arc::clone(self),
            conn: Some(conn),
            created_at,
            version,
        }
    }

    /// Get a connection from the pool
    ///
    /// This method will:
    /// 1. Try to return an existing available connection (descartando as vencidas, invalidadas
    ///    ou quebradas)
    /// 2. Reserve a slot and create a new connection if under max_size (a vaga e reservada ANTES
    ///    de abrir, entao nunca passa de max_size)
    /// 3. Wait for a connection to become available (up to acquire_timeout)
    ///
    /// # Returns
    ///
    /// A PoolGuard that automatically returns the connection when dropped
    pub fn get(self: &Arc<Self>) -> Result<PoolGuard, Error> {
        // `None`: tao longe que nunca vence.
        let deadline = Instant::now().checked_add(Duration::from_secs(self.options.acquire_timeout));

        loop {
            // 1. Conexao existente: pega a primeira que ainda serve, ja contando como emprestada.
            let mut useless = Vec::new(); // desligadas do servidor so depois de abrir a trava
            let candidate = {
                let mut state = self.state.lock().unwrap();
                if state.closed {
                    return Err(Error::PoolError("Pool is closed".to_string()));
                }
                let mut found = None;
                while let Some(pooled) = state.available.pop_front() {
                    if self.is_valid(&pooled, state.invalidate_version) {
                        state.in_use += 1;
                        found = Some(pooled);
                        break;
                    }
                    useless.push(pooled); // vencida/invalidada/quebrada
                }
                found
            };
            drop(useless);
            if let Some(mut pooled) = candidate {
                if self.options.validate && !Self::ping(&mut pooled.conn) {
                    self.release_slot();
                    continue;
                }
                return Ok(self.guard(pooled.conn, pooled.created_at, pooled.version));
            }

            // 2. Vaga nova: reservada sob a trava, conexao aberta fora dela.
            let reserved = {
                let mut state = self.state.lock().unwrap();
                if state.closed {
                    return Err(Error::PoolError("Pool is closed".to_string()));
                }
                if state.available.len() + state.in_use < self.options.max_size {
                    state.in_use += 1;
                    Some(state.invalidate_version)
                } else {
                    None
                }
            };
            if let Some(version) = reserved {
                return match (self.connector)(&self.conn_string) {
                    Ok(conn) => Ok(self.guard(conn, Instant::now(), version)),
                    Err(e) => {
                        // A abertura falhou: a vaga reservada volta.
                        self.release_slot();
                        Err(e)
                    }
                };
            }

            // 3. Espera: a conferencia de capacidade e a espera na MESMA trava (sem perder o aviso).
            let state = self.state.lock().unwrap();
            if state.closed {
                return Err(Error::PoolError("Pool is closed".to_string()));
            }
            if !state.available.is_empty()
                || state.available.len() + state.in_use < self.options.max_size
            {
                continue;
            }
            let remaining = deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
            if remaining.is_zero() {
                return Err(Error::PoolTimeout);
            }
            let _ = self.available_cond.wait_timeout(state, remaining).unwrap();
        }
    }

    /// Devolve uma vaga (conexao descartada, aberta sem sucesso ou retirada com `take`).
    fn release_slot(&self) {
        let mut state = self.state.lock().unwrap();
        state.in_use = state.in_use.saturating_sub(1);
        self.available_cond.notify_one();
    }

    fn expired(&self, created_at: Instant) -> bool {
        self.options.connection_lifetime > 0
            && created_at.elapsed() > Duration::from_secs(self.options.connection_lifetime)
    }

    /// Check if a pooled connection is still valid
    fn is_valid(&self, pooled: &PooledConnection, current_version: u64) -> bool {
        // Conexao inutilizada por falha de I/O ou de protocolo nunca e reaproveitada.
        !pooled.conn.is_broken()
            && !self.expired(pooled.created_at)
            && pooled.version >= current_version
    }

    /// Validacao ativa (`validate = true`): um SELECT trivial numa transacao so de leitura.
    pub(crate) fn ping(conn: &mut Connection) -> bool {
        use super::transaction::{IsolationLevel, TransactionOptions};
        if conn.is_broken() {
            return false;
        }
        let ok = (|| -> Result<(), Error> {
            let options = TransactionOptions::new()
                .isolation_level(IsolationLevel::ReadCommittedReadOnly)
                .read_only(true);
            let mut transaction = conn.transaction_with_options(options)?;
            {
                let mut statement = transaction.prepare("SELECT 1 FROM RDB$DATABASE")?;
                statement.query(())?.count();
            }
            transaction.commit()
        })()
        .is_ok();
        ok && !conn.is_broken()
    }

    /// Return a connection to the pool
    fn return_connection(&self, conn: Connection, created_at: Instant, version: u64) {
        let discarded;
        {
            let mut state = self.state.lock().unwrap();
            state.in_use = state.in_use.saturating_sub(1);

            // Volta ao pool so se: aberto, sem falha, nao invalidado enquanto emprestada, dentro
            // do tempo de vida (contado da ABERTURA) e com espaco.
            let keep = !state.closed
                && !conn.is_broken()
                && version >= state.invalidate_version
                && !self.expired(created_at)
                && state.available.len() < self.options.max_size;
            if keep {
                state.available.push_back(PooledConnection {
                    conn,
                    created_at,
                    version,
                });
                discarded = None;
            } else {
                discarded = Some(conn);
            }

            // Notify waiting threads
            self.available_cond.notify_one();
        }
        // O detach da conexao descartada fica fora da trava.
        drop(discarded);
    }

    /// Invalidate all pooled connections
    ///
    /// Connections currently in use are not affected, but will be
    /// discarded when returned to the pool.
    pub fn invalidate(&self) {
        let mut state = self.state.lock().unwrap();
        state.invalidate_version += 1;
    }

    /// Clear all available connections from the pool
    ///
    /// Connections currently in use are not affected.
    pub fn clear(&self) {
        let cleared = {
            let mut state = self.state.lock().unwrap();
            state.invalidate_version += 1;
            let cleared: Vec<_> = state.available.drain(..).collect();
            self.available_cond.notify_all();
            cleared
        };
        drop(cleared);
    }

    /// Close the pool, preventing new connections from being acquired
    pub fn close(&self) {
        let cleared = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            let cleared: Vec<_> = state.available.drain(..).collect();
            self.available_cond.notify_all();
            cleared
        };
        drop(cleared);
    }

    /// Get the current number of available connections
    pub fn available_count(&self) -> usize {
        self.state.lock().unwrap().available.len()
    }

    /// Get the current number of connections in use
    pub fn in_use_count(&self) -> usize {
        self.state.lock().unwrap().in_use
    }

    /// Get the total number of connections (available + in use)
    pub fn total_count(&self) -> usize {
        let state = self.state.lock().unwrap();
        state.available.len() + state.in_use
    }
}

/// RAII guard that returns a connection to the pool when dropped
///
/// This struct wraps a connection and ensures it is properly returned
/// to the pool when the guard goes out of scope.
pub struct PoolGuard {
    pool: Arc<ConnectionPool>,
    conn: Option<Connection>,
    created_at: Instant,
    version: u64,
}

impl PoolGuard {
    /// Get a mutable reference to the underlying connection
    pub fn connection(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("Connection was already taken")
    }

    /// Take ownership of the connection, preventing it from being returned to the pool
    ///
    /// This is useful when you need to keep the connection beyond the guard's lifetime.
    /// Note: The connection will NOT be returned to the pool, but its slot is (the pool
    /// can open another one in its place).
    pub fn take(mut self) -> Connection {
        let conn = self.conn.take().expect("Connection was already taken");
        self.pool.release_slot();
        conn
    }
}

impl Drop for PoolGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            // O que sobrou na transacao padrao (statement que falhou, prepare sem commit) e
            // abandonado: nem prende o OAT ocioso nem vaza trabalho para o proximo tomador.
            conn.reset_default_for_pool();
            self.pool.return_connection(conn, self.created_at, self.version);
        }
    }
}

impl std::ops::Deref for PoolGuard {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("Connection was already taken")
    }
}

impl std::ops::DerefMut for PoolGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("Connection was already taken")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pool_options_builder() {
        let options = PoolOptions::new()
            .min_size(5)
            .max_size(20)
            .connection_lifetime(3600)
            .validate(true)
            .acquire_timeout(60);

        assert_eq!(options.min_size, 5);
        assert_eq!(options.max_size, 20);
        assert_eq!(options.connection_lifetime, 3600);
        assert!(options.validate);
        assert_eq!(options.acquire_timeout, 60);
    }

    #[test]
    fn test_pool_options_default() {
        let options = PoolOptions::default();

        assert_eq!(options.min_size, 0);
        assert_eq!(options.max_size, 10);
        assert_eq!(options.connection_lifetime, 0);
        assert!(!options.validate);
        assert_eq!(options.acquire_timeout, 30);
    }
}

#[cfg(test)]
mod tests_behavior {
    use super::*;
    use crate::connection::tests_tx::connection;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pool_with(options: PoolOptions, delay_ms: u64) -> (Arc<ConnectionPool>, Arc<AtomicUsize>) {
        let opened = Arc::new(AtomicUsize::new(0));
        let counter = opened.clone();
        let connector: Connector = Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            Ok(connection(Vec::new()))
        });
        (ConnectionPool::with_connector("firebird://u:p@h/db", options, connector).unwrap(), opened)
    }

    #[test]
    fn concurrent_gets_never_open_more_than_max_size() {
        let (pool, opened) = pool_with(PoolOptions::new().max_size(3).acquire_timeout(1), 60);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let pool = pool.clone();
                std::thread::spawn(move || {
                    let guard = pool.get();
                    // segura a conexao ate todas as threads tentarem
                    std::thread::sleep(Duration::from_millis(1500));
                    guard.is_ok()
                })
            })
            .collect();
        let granted = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
        assert_eq!(granted, 3);
        assert_eq!(opened.load(Ordering::SeqCst), 3, "a corrida abriu conexao alem do max_size");
        assert!(pool.total_count() <= 3);
    }

    /// "Espere para sempre" costuma ser escrito como o maior numero: a conta do prazo estourava.
    #[test]
    fn the_largest_timeout_waits_instead_of_panicking() {
        let (pool, _) = pool_with(PoolOptions::new().max_size(1).acquire_timeout(u64::MAX), 0);
        let guard = pool.get().unwrap();
        let waiting = std::thread::spawn({
            let pool = pool.clone();
            move || pool.get().is_ok()
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiting.is_finished());
        drop(guard);
        assert!(waiting.join().unwrap());
    }

    /// Descartar conexoes velhas conversa com o servidor: nao pode ser com a trava do pool.
    #[test]
    fn discarding_old_connections_does_not_hold_up_the_others() {
        let mute: Connector = Arc::new(|_| Ok(crate::connection::tests_tx::mute_connection()));
        let pool = ConnectionPool::with_connector("x", PoolOptions::new(), mute).unwrap();
        drop(pool.get().unwrap());
        pool.invalidate();
        let started = Instant::now();
        let discarding = std::thread::spawn({
            let pool = pool.clone();
            move || drop(pool.get().unwrap())
        });
        let mut slowest = Duration::ZERO;
        while !discarding.is_finished() {
            let asked = Instant::now();
            pool.available_count();
            slowest = slowest.max(asked.elapsed());
            std::thread::sleep(Duration::from_millis(5));
        }
        discarding.join().unwrap();
        assert!(started.elapsed() > Duration::from_secs(1), "o descarte nem esperou o servidor");
        assert!(slowest < Duration::from_millis(500), "{slowest:?}");
    }

    #[test]
    fn take_returns_the_slot_and_a_failed_open_frees_its_reservation() {
        let (pool, opened) = pool_with(PoolOptions::new().max_size(1).acquire_timeout(1), 0);
        let taken = pool.get().unwrap().take();
        assert_eq!(pool.in_use_count(), 0, "take() deixou a vaga presa");
        let second = pool.get().unwrap(); // abre outra no lugar
        assert_eq!(opened.load(Ordering::SeqCst), 2);
        drop(second);
        drop(taken);
        // conexao que falha ao abrir devolve a vaga reservada
        let fails: Connector = Arc::new(|_| Err(Error::PoolError("sem servidor".into())));
        let pool = ConnectionPool::with_connector("x", PoolOptions::new().max_size(1), fails).unwrap();
        assert!(pool.get().is_err());
        assert_eq!(pool.in_use_count(), 0);
        assert!(pool.get().is_err()); // nao ficou "cheio"
    }

    #[test]
    fn broken_or_invalidated_connections_are_not_reused() {
        let (pool, opened) = pool_with(PoolOptions::new().max_size(2), 0);
        // quebrada durante o uso: nao volta ao pool
        let guard = pool.get().unwrap();
        guard.mark_broken();
        drop(guard);
        assert_eq!(pool.available_count(), 0);
        assert_eq!(pool.in_use_count(), 0);
        // boa: volta e e reaproveitada
        drop(pool.get().unwrap());
        assert_eq!(pool.available_count(), 1);
        drop(pool.get().unwrap());
        assert_eq!(opened.load(Ordering::SeqCst), 2);
        // invalidada ENQUANTO emprestada: descartada na devolucao
        let guard = pool.get().unwrap();
        pool.invalidate();
        drop(guard);
        assert_eq!(pool.available_count(), 0);
        // quebrada enquanto parada no pool: descartada ao pegar
        let guard = pool.get().unwrap();
        drop(guard);
        let before = opened.load(Ordering::SeqCst);
        {
            let state = pool.state.lock().unwrap();
            state.available[0].conn.mark_broken();
        }
        let again = pool.get().unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), before + 1);
        drop(again);
    }

    #[test]
    fn returning_a_connection_does_not_renew_its_lifetime() {
        let (pool, opened) = pool_with(PoolOptions::new().max_size(1).connection_lifetime(1), 0);
        drop(pool.get().unwrap());
        std::thread::sleep(Duration::from_millis(700));
        drop(pool.get().unwrap()); // devolver nao zera o relogio
        std::thread::sleep(Duration::from_millis(700));
        // 1,4 s desde a abertura: vencida, abre outra
        drop(pool.get().unwrap());
        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn default_transaction_left_open_is_rolled_back_when_the_connection_returns() {
        use crate::wireprotocol::fluxo_de_fio::response;
        let connector: Connector = Arc::new(|_| {
            // so a resposta do rollback e a sentinela
            let mut bytes = response(0, &[]);
            bytes.extend(response(9, &[]));
            Ok(connection(bytes))
        });
        let pool = ConnectionPool::with_connector("x", PoolOptions::new().max_size(1), connector).unwrap();
        let guard = pool.get().unwrap();
        guard.test_set_default(11); // statement que falhou/prepare sem commit deixou aberta
        drop(guard);
        assert_eq!(pool.available_count(), 1);
        let again = pool.get().unwrap();
        assert_eq!(again.test_default_handle(), -1);
        assert_eq!(again.test_next_response_handle(), 9, "rollback nao foi enviado ao devolver");
    }

    /// Servidor que nao responde ao rollback: a devolucao desiste no prazo curto de limpeza, nao no
    /// do socket (que pode nem existir), descarta a conexao e libera a vaga.
    #[test]
    fn returning_a_connection_to_a_mute_server_frees_the_slot_in_the_cleanup_deadline() {
        let connector: Connector = Arc::new(|_| Ok(connection(Vec::new())));
        let pool = ConnectionPool::with_connector("x", PoolOptions::new().max_size(1), connector).unwrap();
        let guard = pool.get().unwrap();
        guard.test_set_default(11);
        let started = Instant::now();
        drop(guard);
        assert!(started.elapsed() < Duration::from_millis(2700), "{:?}", started.elapsed());
        assert_eq!((pool.available_count(), pool.in_use_count()), (0, 0));
    }

    /// Rollback recusado pelo servidor: a transacao antiga continua aberta nessa conexao, que nao
    /// pode ir para o proximo.
    #[test]
    fn a_connection_whose_rollback_was_refused_does_not_return_to_the_pool() {
        use crate::wireprotocol::fluxo_de_fio::{gds_error, response};
        let connector: Connector = Arc::new(|_| Ok(connection(response(0, &gds_error()))));
        let pool = ConnectionPool::with_connector("x", PoolOptions::new().max_size(1), connector).unwrap();
        let guard = pool.get().unwrap();
        guard.test_set_default(11);
        drop(guard);
        assert_eq!(pool.available_count(), 0);
        assert_eq!(pool.in_use_count(), 0, "a vaga e devolvida");
        assert_eq!(pool.get().unwrap().test_default_handle(), -1);
    }
}
