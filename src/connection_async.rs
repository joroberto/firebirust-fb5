//! API assincrona: a mesma da sincrona, com `.await`. O motor esta em `worker.rs`.

use std::future::Future;
use std::marker::PhantomData;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use super::conn_params::ConnParams;
use super::connection::Connection;
use super::error::Error;
use super::params::Params;
use super::row::{MappedRows, Row, Rows};
use super::statement::{
    BatchError, BatchPhase, BatchSummary, BatchTransaction, ColumnInfo, ColumnMetadata, ParamRows, QueryEnd,
    StatementState, column_metadata, column_names, describe_columns,
};
use super::transaction::TransactionOptions;
use super::worker::{self, Handle, Life, Pending};
use super::xsqlvar::XSQLVar;

/// Conexao assincrona, para qualquer runtime (tokio, async-std, smol ou nenhum).
///
/// Cada uma tem uma thread propria que fala com o servidor. Soltar a conexao volta na hora e essa
/// thread desliga do servidor sozinha; quem precisa saber que ja desligou usa [`close`](Self::close).
///
/// Largar uma future no meio (um `timeout` do runtime, por exemplo) deixa a conexao pronta para o
/// proximo comando. Um comando com autocommit largado e desfeito, a nao ser que o commit ja tivesse
/// saido: ai pode ter sido confirmado. Se o servidor nao responde, a operacao largada e cortada em
/// `socket_timeout` segundos (30 sem essa opcao) e a conexao fica [`is_broken`](Self::is_broken).
///
/// Sem `connect_timeout` na URL, abrir o TCP tem esse mesmo prazo por endereco.
///
/// ```no_run
/// # use firebirust::{ConnectionAsync, Error};
/// # async fn exemplo() -> Result<(), Error> {
/// let mut conn = ConnectionAsync::connect("firebird://user:pass@host/database").await?;
/// let mut stmt = conn.prepare("SELECT NAME FROM T WHERE ID > ?").await?;
/// for row in stmt.query((10,)).await? {
///     println!("{}", row.get::<String>(0)?);
/// }
/// drop(stmt);
/// let mut trans = conn.transaction().await?;
/// trans.execute("DELETE FROM T WHERE ID = ?", (10,)).await?;
/// trans.commit().await?;
/// # Ok(())
/// # }
/// ```
pub struct ConnectionAsync {
    pub(crate) handle: Handle,
}

impl ConnectionAsync {
    pub fn connect(conn_string: &str) -> Pending<'static, Result<ConnectionAsync, Error>> {
        Self::open(conn_string, false, |conn| conn)
    }

    pub fn create_database(conn_string: &str) -> Pending<'static, Result<ConnectionAsync, Error>> {
        Self::open(conn_string, true, |conn| conn)
    }

    /// `wrap` recebe a conexao na thread dela; ver [`worker::start`].
    pub(crate) fn open<T: Send + 'static>(
        conn_string: &str,
        create: bool,
        wrap: impl FnOnce(ConnectionAsync) -> T + Send + 'static,
    ) -> Pending<'static, Result<T, Error>> {
        let target = ConnParams::from_url(conn_string);
        Pending::new(async move {
            let (params, mut options) = target?;
            let limit = worker::abandon_limit(&options);
            // A abertura do TCP nao pode ser interrompida: sem prazo, uma largada prenderia a thread
            // (e a vaga no pool) pelo tempo do sistema, de mais de 2 minutos no Linux.
            options.entry("connect_timeout".to_owned()).or_insert_with(|| limit.as_secs().to_string());
            let open = move |life: &Life| Connection::open(params, options, create, |stream| life.publish(stream));
            worker::start(limit, open, |handle| wrap(ConnectionAsync { handle })).await?
        })
    }

    /// A conexao esta inutilizada? Quem a guarda (pool) a descarta.
    pub fn is_broken(&self) -> bool {
        self.handle.is_broken()
    }

    /// Desfaz o que ficou aberto, desliga do servidor e espera a confirmacao.
    pub fn close(self) -> Pending<'static, Result<(), Error>> {
        Pending::new(async move {
            let detach = self.handle.call(|worker| {
                worker.reset();
                worker.conn.detach()
            });
            detach.await?
        })
    }

    pub fn execute_batch(&mut self, query: &str) -> Pending<'_, Result<(), Error>> {
        execute_batch(&self.handle, None, query)
    }

    pub fn execute<P: Params>(&mut self, query: &str, params: P) -> Pending<'_, Result<(), Error>> {
        execute(&self.handle, None, query, params)
    }

    pub fn prepare(&mut self, query: &str) -> Pending<'_, Result<StatementAsync<'_>, Error>> {
        prepare(&self.handle, None, true, query)
    }

    /// Prepare a statement without autocommit: `commit` ou `rollback` da conexao encerram.
    pub fn prepare_no_autocommit(&mut self, query: &str) -> Pending<'_, Result<StatementAsync<'_>, Error>> {
        prepare(&self.handle, None, false, query)
    }

    /// Confirma e encerra a transacao padrao, se ha uma aberta. Se um comando com autocommit falhou
    /// nela e a future dele foi largada, devolve antes esse erro, uma vez, sem confirmar nada.
    pub fn commit(&self) -> Pending<'_, Result<(), Error>> {
        Pending::new(async move {
            let (result, told) = self.handle.call(|worker| worker.conn.commit_or_tell()).await?;
            if told {
                self.handle.later(|worker| worker.conn.failure_was_seen(), |_| ());
            }
            result
        })
    }

    /// Desfaz e encerra a transacao padrao, se ha uma aberta.
    pub fn rollback(&mut self) -> Pending<'_, Result<(), Error>> {
        Pending::new(async move { self.handle.call(|worker| worker.conn.rollback()).await? })
    }

    /// Como [`Connection::hold_snapshot`].
    pub fn hold_snapshot(&mut self) -> Pending<'_, Result<(), Error>> {
        Pending::new(async move {
            let hold = self.handle.call_creating(
                |worker| worker.conn.hold_snapshot(),
                |held, worker| {
                    if held.is_ok() {
                        worker.conn.reset_default_for_pool();
                    }
                },
            );
            hold.await?
        })
    }

    pub fn transaction(&mut self) -> Pending<'_, Result<TransactionAsync<'_>, Error>> {
        begin(&self.handle, |conn| conn._begin_trans())
    }

    pub fn transaction_with_options(
        &mut self,
        options: TransactionOptions,
    ) -> Pending<'_, Result<TransactionAsync<'_>, Error>> {
        begin(&self.handle, move |conn| conn._begin_trans_with_options(&options))
    }

    /// Conexao sincrona ja aberta, com o prazo de abandono dado.
    #[cfg(test)]
    pub(crate) fn for_test(conn: Connection, limit: std::time::Duration) -> ConnectionAsync {
        crate::tests_async::block_on(Self::start_for_test(limit, move || Ok(conn), |conn| conn)).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn start_for_test<T: Send + 'static>(
        limit: std::time::Duration,
        open: impl FnOnce() -> Result<Connection, Error> + Send + 'static,
        wrap: impl FnOnce(ConnectionAsync) -> T + Send + 'static,
    ) -> Pending<'static, Result<T, Error>> {
        Pending::new(async move {
            let open = move |life: &Life| {
                let conn = open()?;
                conn.with_stream(|stream| life.publish(stream));
                Ok(conn)
            };
            worker::start(limit, open, |handle| wrap(ConnectionAsync { handle })).await?
        })
    }

    #[cfg(test)]
    pub(crate) fn open_for_test(
        conn_string: &str,
        limit: std::time::Duration,
    ) -> Pending<'static, Result<ConnectionAsync, Error>> {
        let (params, options) = ConnParams::from_url(conn_string).unwrap();
        Pending::new(async move {
            let open = move |life: &Life| Connection::open(params, options, false, |stream| life.publish(stream));
            worker::start(limit, open, |handle| ConnectionAsync { handle }).await?
        })
    }
}

// Comuns a conexao (`trans` = `None`, autocommit) e a transacao explicita. Os parametros sao
// convertidos aqui, antes de a future existir: ela nao guarda nada emprestado de quem chamou.

fn execute_batch<'conn>(handle: &'conn Handle, trans: Option<u64>, query: &str) -> Pending<'conn, Result<(), Error>> {
    let query = query.to_owned();
    Pending::new(async move {
        let run = handle.call(move |worker| worker.conn._execute_batch(&query, worker.transaction(trans)?));
        run.await?
    })
}

fn execute<'conn>(
    handle: &'conn Handle,
    trans: Option<u64>,
    query: &str,
    params: impl Params,
) -> Pending<'conn, Result<(), Error>> {
    let (query, params) = (query.to_owned(), params.__bind());
    Pending::new(async move {
        let params = params?;
        let run = handle.call(move |worker| worker.conn._execute(&query, params, worker.transaction(trans)?));
        run.await?
    })
}

fn prepare<'conn>(
    handle: &'conn Handle,
    trans: Option<u64>,
    autocommit: bool,
    query: &str,
) -> Pending<'conn, Result<StatementAsync<'conn>, Error>> {
    let query = query.to_owned();
    Pending::new(async move {
        let prepared = handle.call_creating(
            move |worker| {
                let state = worker.conn.prepare_state(&query, worker.transaction(trans)?, autocommit)?;
                let xsqlda = state.xsqlda.clone();
                Ok::<_, Error>((worker.keep_statement(state), xsqlda))
            },
            |prepared, worker| {
                if let Ok((id, _)) = prepared {
                    worker.drop_statement(id);
                }
            },
        );
        let (id, xsqlda) = prepared.await??;
        Ok(StatementAsync { handle, id, xsqlda, last_affected: Some(0) })
    })
}

fn begin<'conn>(
    handle: &'conn Handle,
    begin: impl FnOnce(&mut Connection) -> Result<i32, Error> + Send + 'static,
) -> Pending<'conn, Result<TransactionAsync<'conn>, Error>> {
    Pending::new(async move {
        let started = handle.call_creating(
            move |worker| worker.begin(begin),
            |started, worker| {
                if let Ok(id) = started {
                    worker.drop_transaction(id);
                }
            },
        );
        let id = started.await??;
        Ok(TransactionAsync { handle, id, finished: false, conn: PhantomData })
    })
}

/// Statement preparado numa [`ConnectionAsync`]. Soltar volta na hora; o servidor o solta antes do
/// proximo comando.
pub struct StatementAsync<'conn> {
    handle: &'conn Handle,
    id: u64,
    xsqlda: Arc<Vec<XSQLVar>>,
    last_affected: Option<usize>,
}

impl StatementAsync<'_> {
    /// Roda `operation` na thread e traz junto a contagem de linhas.
    fn run<'a, T: Send + 'static>(
        &'a mut self,
        operation: impl FnOnce(&Connection, &mut StatementState) -> T + Send + 'static,
    ) -> Pending<'a, Result<T, Error>> {
        Pending::new(async move {
            let id = self.id;
            self.last_affected = None;
            let run = self.handle.call(move |worker| {
                let (conn, state) = worker.statement(id);
                (operation(conn, state), state.last_affected)
            });
            let (result, affected) = run.await?;
            self.last_affected = affected;
            Ok(result)
        })
    }

    /// Largada no meio, a leitura para no fim do lote de linhas que ja estava a caminho.
    pub fn query<P: Params>(&mut self, params: P) -> Pending<'_, Result<Rows, Error>> {
        let params = params.__bind();
        let run = self.run(move |conn, state| state.query(conn, params));
        Pending::new(async move { run.await? })
    }

    pub fn execute<P: Params>(&mut self, params: P) -> Pending<'_, Result<(), Error>> {
        let query = self.query(params);
        Pending::new(async move { query.await.map(|_| ()) })
    }

    /// Como `query`, com cada linha passada por `f`. A future e `Send` quando `f` e.
    pub fn query_map<T, P, F>(&mut self, params: P, f: F) -> QueryMap<'_, F>
    where
        P: Params,
        F: FnMut(&Row) -> Result<T, Error>,
    {
        QueryMap { query: self.query(params), map: Some(f) }
    }

    /// Como [`Statement::query_each`](super::Statement::query_each), inclusive no `panic` de `each`,
    /// que chega a quem espera. `each` roda na thread da conexao, nao na do runtime; se a future for
    /// largada, para de ser chamada e, com autocommit, a transacao e desfeita.
    pub fn query_each<P, F>(&mut self, params: P, mut each: F) -> Pending<'_, Result<QueryEnd, Error>>
    where
        P: Params,
        F: FnMut(&Row) -> Result<ControlFlow<()>, Error> + Send + 'static,
    {
        let params = params.__bind();
        let run = self.run(move |conn, state| {
            let mut panicked = None;
            let end = state.query_each(conn, params, |row| {
                catch_unwind(AssertUnwindSafe(|| each(row))).unwrap_or_else(|panic| {
                    panicked = Some(panic);
                    Err(std::io::Error::other("panic na funcao de query_each").into()) // desfaz
                })
            });
            panicked.map_or(Ok(end), Err)
        });
        Pending::new(async move { run.await?.unwrap_or_else(|panic| resume_unwind(panic)) })
    }

    /// Como [`Statement::execute_many`](super::Statement::execute_many). As linhas sao convertidas
    /// nesta chamada, antes do `.await`.
    pub fn execute_many<I>(&mut self, rows: I) -> Pending<'_, Result<BatchSummary, BatchError>>
    where
        I: IntoIterator,
        I::Item: Params,
    {
        let rows = ParamRows::collect(rows);
        let count = rows.as_ref().map_or(0, ParamRows::len);
        let run = self.run(move |conn, state| state.execute_many(conn, rows));
        Pending::new(async move {
            run.await.unwrap_or_else(|error| {
                Err(BatchError {
                    phase: BatchPhase::Execute,
                    row: None,
                    error,
                    cleanup_error: None,
                    affected: Vec::new(),
                    unknown: Some(0..count),
                    transaction: BatchTransaction::Unknown,
                })
            })
        })
    }

    pub fn column_count(&self) -> usize {
        self.xsqlda.len()
    }

    pub fn column_names(&self) -> Vec<&str> {
        column_names(&self.xsqlda)
    }

    /// Get column metadata for all columns (DB-API 2.0 style description).
    pub fn description(&self) -> Vec<ColumnInfo> {
        describe_columns(&self.xsqlda)
    }

    pub fn column_metadata(&self, col: usize) -> Option<ColumnMetadata<'_>> {
        column_metadata(&self.xsqlda, col)
    }

    /// Linhas afetadas pela ultima execucao, 0 se o servidor nao informou.
    pub fn rowcount(&self) -> usize {
        self.last_affected.unwrap_or(0)
    }

    /// Linhas afetadas pela ultima execucao; `None` = desconhecida (nao informada, ou a future foi
    /// largada).
    pub fn affected_rows(&self) -> Option<usize> {
        self.last_affected
    }
}

impl Drop for StatementAsync<'_> {
    fn drop(&mut self) {
        let id = self.id;
        self.handle.later(move |worker| worker.drop_statement(id), |_| ());
    }
}

/// Resposta de [`StatementAsync::query_map`].
#[must_use = "nada acontece sem `.await`"]
pub struct QueryMap<'conn, F> {
    query: Pending<'conn, Result<Rows, Error>>,
    map: Option<F>,
}

// `map` nunca e fixada na memoria: so sai daqui inteira.
impl<F> Unpin for QueryMap<'_, F> {}

impl<T, F> Future for QueryMap<'_, F>
where
    F: FnMut(&Row) -> Result<T, Error>,
{
    type Output = Result<MappedRows<F>, Error>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let rows = std::task::ready!(Pin::new(&mut self.query).poll(context));
        let map = self.map.take().expect("future usada depois de terminar");
        Poll::Ready(rows.map(|rows| rows.mapped(map)))
    }
}

/// Transacao explicita numa [`ConnectionAsync`]. Solta sem `commit` nem `rollback`, e desfeita antes
/// do proximo comando da conexao.
pub struct TransactionAsync<'conn> {
    handle: &'conn Handle,
    id: u64,
    finished: bool,
    conn: PhantomData<&'conn mut ConnectionAsync>,
}

impl TransactionAsync<'_> {
    pub fn new(conn: &mut ConnectionAsync) -> Pending<'_, Result<TransactionAsync<'_>, Error>> {
        conn.transaction()
    }

    pub fn execute_batch(&mut self, query: &str) -> Pending<'_, Result<(), Error>> {
        execute_batch(self.handle, Some(self.id), query)
    }

    pub fn execute<P: Params>(&mut self, query: &str, params: P) -> Pending<'_, Result<(), Error>> {
        execute(self.handle, Some(self.id), query, params)
    }

    pub fn prepare(&mut self, query: &str) -> Pending<'_, Result<StatementAsync<'_>, Error>> {
        prepare(self.handle, Some(self.id), false, query)
    }

    pub fn commit(&mut self) -> Pending<'_, Result<(), Error>> {
        self.end(true)
    }

    pub fn rollback(&mut self) -> Pending<'_, Result<(), Error>> {
        self.end(false)
    }

    fn end(&mut self, commit: bool) -> Pending<'_, Result<(), Error>> {
        Pending::new(async move {
            let id = self.id;
            self.handle.call(move |worker| worker.end_transaction(id, commit)).await??;
            self.finished = true;
            Ok(())
        })
    }
}

impl Drop for TransactionAsync<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let id = self.id;
            self.handle.later(move |worker| worker.drop_transaction(id), |_| ());
        }
    }
}
