//! Versao assincrona contra o servidor falso: ordem exata dos pedidos, futures largadas em cada
//! ponto, prazos e pool. Nenhum runtime: so o `block_on` daqui (os testes com tokio estao no fim).

use crate::connection_async::ConnectionAsync;
use crate::fake_server::{FakeServer, Step, join};
use crate::pool_async::{Connector, ConnectionPoolAsync};
use crate::wireprotocol::{BUFFER_LEN, WireProtocol};
use crate::wireprotocol::fluxo_de_fio::{
    allocate_request, gds_error, prepare_request, response, response_buf, u32b, xdr,
};
use crate::*;
use std::future::Future;
use std::net::TcpListener;
use std::ops::ControlFlow;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

struct Unpark(Thread);
impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}
/// O menor executor possivel: o driver nao pode depender de mais do que isto.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return output;
        }
        thread::park_timeout(Duration::from_secs(20));
    }
}
/// Uma cutucada so, sem esperar.
fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
    Pin::new(future).poll(&mut Context::from_waker(Waker::noop()))
}
fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < Duration::from_secs(5), "nao aconteceu: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

const STMT: u32 = 5;
const TRANS: i32 = 77;
const SQL: &str = "SELECT C FROM T";
const LIMIT: Duration = Duration::from_millis(400);

fn begin() -> Vec<u8> {
    let tpb = WireProtocol::tpb(&TransactionOptions::default());
    join(&[u32b(OP_TRANSACTION), u32b(0), xdr(&tpb)])
}
fn end(op: u32) -> Vec<u8> {
    join(&[u32b(op), u32b(TRANS as u32)])
}
fn free(mode: u32) -> Vec<u8> {
    join(&[u32b(OP_FREE_STATEMENT), u32b(STMT), u32b(mode)])
}
fn immediate(trans: i32, sql: &str) -> Vec<u8> {
    join(&[u32b(OP_EXEC_IMMEDIATE), u32b(trans as u32), u32b(0), u32b(3), xdr(sql.as_bytes()), u32b(0), u32b(BUFFER_LEN)])
}
fn ok(n: usize) -> Vec<u8> {
    response(0, &[]).repeat(n)
}
/// Describe de um INTEGER chamado C.
fn describe(stmt_type: u32) -> Vec<u8> {
    crate::connection::tests_tx::describe_one_column(stmt_type, SQL_TYPE_LONG, 4)
}
fn prepared(own: bool, stmt_type: u32) -> Vec<Step> {
    let mut steps = Vec::new();
    if own {
        steps.extend([Step::Expect(begin()), Step::Send(response(TRANS as u32, &[]))]);
    }
    steps.extend([
        Step::Expect(join(&[allocate_request(), prepare_request(-1, TRANS, SQL)])),
        Step::Send(join(&[response(STMT, &[]), response_buf(0, &describe(stmt_type), &[])])),
    ]);
    steps
}
/// Linhas de um INTEGER; `more` = o lote acaba mas ha outros.
fn rows(values: std::ops::Range<i32>, more: bool) -> Vec<u8> {
    let mut v = Vec::new();
    for n in values {
        v.extend(join(&[u32b(OP_FETCH_RESPONSE), u32b(0), u32b(1), u32b(0), n.to_be_bytes().to_vec()]));
    }
    v.extend(join(&[u32b(OP_FETCH_RESPONSE), u32b(if more { 0 } else { 100 }), u32b(0)]));
    v
}
/// Proximo comando depois do que foi largado: prova que a limpeza veio antes.
fn next_command() -> Vec<Step> {
    vec![
        Step::Expect(begin()),
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(immediate(TRANS, "DROP TABLE T")),
        Step::Send(ok(1)),
        Step::Expect(end(OP_COMMIT)),
        Step::Send(ok(1)),
    ]
}
fn chain(parts: Vec<Vec<Step>>) -> Vec<Step> {
    parts.into_iter().flatten().collect()
}
fn connect(server: &FakeServer) -> ConnectionAsync {
    ConnectionAsync::for_test(server.connection(), LIMIT)
}

// ---- o mesmo que a sincrona ----

#[test]
fn a_query_sends_the_same_bytes_as_the_synchronous_one() {
    let steps = chain(vec![
        prepared(true, ISC_INFO_SQL_STMT_SELECT),
        vec![
            Step::Skip, // execute + fetch
            Step::Send(join(&[ok(1), rows(0..3, true)])),
            Step::Skip,
            Step::Send(rows(3..5, false)),
            Step::Expect(join(&[free(1), end(OP_COMMIT)])),
            Step::Send(ok(2)),
            Step::Expect(free(2)),
        ],
    ]);
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    block_on(async {
        let mut stmt = conn.prepare(SQL).await.unwrap();
        assert_eq!((stmt.column_count(), stmt.column_names()), (1, vec!["C"]));
        assert_eq!(stmt.description()[0].type_name(), "INTEGER");
        assert_eq!(stmt.column_metadata(0).unwrap().0, SQL_TYPE_LONG);
        let values: Vec<i32> = stmt.query(()).await.unwrap().map(|r| r.get(0).unwrap()).collect();
        assert_eq!(values, [0, 1, 2, 3, 4]);
        assert_eq!((stmt.affected_rows(), stmt.rowcount()), (Some(5), 5));
    });
    drop(conn);
    server.verify();
}

#[test]
fn a_transaction_is_ended_once_and_only_by_the_caller() {
    let steps = vec![
        Step::Skip,
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(immediate(TRANS, "DROP TABLE T")),
        Step::Send(ok(1)),
        Step::Expect(end(OP_COMMIT)),
        Step::Send(ok(1)),
        // a segunda foi esquecida aberta: rollback, antes do proximo comando
        Step::Skip,
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(end(OP_ROLLBACK)),
        Step::Send(ok(1)),
        Step::Expect(begin()),
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(immediate(TRANS, "DROP TABLE T")),
        Step::Send(ok(1)),
        Step::Expect(end(OP_COMMIT)),
        Step::Send(ok(1)),
    ];
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    block_on(async {
        let mut trans = conn.transaction().await.unwrap();
        trans.execute_batch("DROP TABLE T").await.unwrap();
        trans.commit().await.unwrap();
        assert!(trans.execute_batch("DROP TABLE T").await.is_err(), "transacao ja encerrada");
        drop(trans);
        let trans = conn.transaction_with_options(TransactionOptions::snapshot()).await.unwrap();
        drop(trans);
        conn.execute_batch("DROP TABLE T").await.unwrap();
    });
    drop(conn);
    server.verify();
}

/// Erro do servidor e erro de parametro chegam a quem chamou; a conexao segue boa.
#[test]
fn errors_come_back_through_the_future() {
    let steps = chain(vec![
        vec![
            Step::Expect(begin()),
            Step::Send(response(TRANS as u32, &[])),
            Step::Expect(immediate(TRANS, "X")),
            Step::Send(response(0, &gds_error())),
            Step::Expect(end(OP_ROLLBACK)),
            Step::Send(ok(1)),
        ],
        next_command(),
    ]);
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let too_long = "x".repeat(70_000);
    block_on(async {
        let e = conn.execute_batch("X").await.unwrap_err();
        assert!(matches!(e, Error::FirebirdError(_)), "{e:?}");
        let e = conn.execute("X", (&too_long[..],)).await.unwrap_err();
        assert!(matches!(e, Error::ParamError(_)), "{e:?}");
        assert!(!conn.is_broken());
        conn.execute_batch("DROP TABLE T").await.unwrap();
    });
    drop(conn);
    server.verify();
    assert!(matches!(block_on(ConnectionAsync::connect("nada")), Err(Error::UrlError(_))));
}

// ---- futures largadas ----

#[test]
fn a_future_that_was_never_polled_does_nothing() {
    let server = FakeServer::new(Vec::new());
    let mut conn = connect(&server);
    drop(conn.prepare(SQL));
    drop(conn.transaction());
    drop(conn.execute_batch("DROP TABLE T"));
    drop(conn);
    server.verify();
}

/// Prepare largado no meio: quando a resposta chega, o statement e solto e a transacao encerrada
/// ANTES do comando seguinte, que ja estava na fila.
#[test]
fn an_abandoned_prepare_is_cleaned_up_before_the_next_command() {
    let mut steps = prepared(true, ISC_INFO_SQL_STMT_SELECT);
    steps.insert(3, Step::Pause(Duration::from_millis(150)));
    steps.extend([Step::Expect(join(&[free(2), end(OP_ROLLBACK)])), Step::Send(ok(2))]);
    steps.extend(next_command());
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let mut prepare = conn.prepare(SQL);
    assert!(poll_once(&mut prepare).is_pending());
    thread::sleep(Duration::from_millis(60)); // a thread esta esperando a resposta
    drop(prepare);
    block_on(conn.execute_batch("DROP TABLE T")).unwrap();
    drop(conn);
    server.verify();
}

/// O mesmo quando o resultado ja estava pronto e ninguem o retirou.
#[test]
fn a_ready_result_nobody_took_is_cleaned_up_before_the_next_command() {
    let mut steps = prepared(true, ISC_INFO_SQL_STMT_SELECT);
    steps.extend([Step::Expect(join(&[free(2), end(OP_ROLLBACK)])), Step::Send(ok(2))]);
    steps.extend([
        Step::Skip,
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(end(OP_ROLLBACK)),
        Step::Send(ok(1)),
    ]);
    steps.extend(next_command());
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let mut prepare = conn.prepare(SQL);
    assert!(poll_once(&mut prepare).is_pending());
    thread::sleep(Duration::from_millis(100));
    drop(prepare);
    let mut trans = conn.transaction();
    assert!(poll_once(&mut trans).is_pending());
    thread::sleep(Duration::from_millis(100));
    drop(trans);
    block_on(conn.execute_batch("DROP TABLE T")).unwrap();
    drop(conn);
    server.verify();
}

/// Commit largado que o servidor confirmou: nenhum rollback no handle, que ele pode ja ter dado a
/// outra transacao.
#[test]
fn an_abandoned_commit_that_was_confirmed_is_not_rolled_back() {
    let steps = chain(vec![
        vec![
            Step::Skip,
            Step::Send(response(TRANS as u32, &[])),
            Step::Expect(end(OP_COMMIT)),
            Step::Pause(Duration::from_millis(100)),
            Step::Send(ok(1)),
        ],
        next_command(),
    ]);
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let mut trans = block_on(conn.transaction()).unwrap();
    let mut commit = trans.commit();
    assert!(poll_once(&mut commit).is_pending());
    thread::sleep(Duration::from_millis(40));
    drop(commit);
    drop(trans);
    block_on(conn.execute_batch("DROP TABLE T")).unwrap();
    drop(conn);
    server.verify();
}

/// Comando largado antes de a thread chegar nele: nao e enviado.
#[test]
fn a_command_abandoned_in_the_queue_is_never_sent() {
    let steps = vec![
        Step::Expect(begin()),
        Step::Pause(Duration::from_millis(120)),
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(immediate(TRANS, "A")),
        Step::Send(ok(1)),
        Step::Expect(end(OP_COMMIT)),
        Step::Send(ok(1)),
    ];
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let mut first = conn.execute_batch("A");
    assert!(poll_once(&mut first).is_pending());
    thread::sleep(Duration::from_millis(40));
    drop(first); // ja saiu: vai ate o fim
    let mut second = conn.execute_batch("DROP TABLE T");
    assert!(poll_once(&mut second).is_pending());
    drop(second);
    drop(conn);
    server.verify();
}

/// Leitura longa largada: para no fim do lote que ja estava a caminho.
#[test]
fn an_abandoned_query_stops_at_the_end_of_the_batch() {
    let steps = chain(vec![
        prepared(true, ISC_INFO_SQL_STMT_SELECT),
        vec![
            Step::Skip,
            Step::Pause(Duration::from_millis(100)),
            Step::Send(join(&[ok(1), rows(0..3, true)])),
            Step::Expect(join(&[free(1), end(OP_ROLLBACK)])),
            Step::Send(ok(2)),
            Step::Expect(join(&[free(2), begin()])),
            Step::Send(join(&[ok(1), response(TRANS as u32, &[])])),
        ],
        next_command().split_off(2),
    ]);
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let mut stmt = block_on(conn.prepare(SQL)).unwrap();
    let mut query = stmt.query(());
    assert!(poll_once(&mut query).is_pending());
    thread::sleep(Duration::from_millis(40));
    drop(query);
    drop(stmt);
    block_on(conn.execute_batch("DROP TABLE T")).unwrap();
    drop(conn);
    server.verify();
}

#[test]
fn query_each_delivers_the_rows_and_stops_calling_when_abandoned() {
    let read = |last: u32| {
        chain(vec![
            prepared(true, ISC_INFO_SQL_STMT_SELECT),
            vec![
                Step::Skip,
                Step::Send(join(&[ok(1), rows(0..50, false)])),
                Step::Expect(join(&[free(1), end(last)])),
                Step::Send(ok(2)),
                Step::Expect(free(2)),
            ],
        ])
    };
    // ate o fim
    let server = FakeServer::new(read(OP_COMMIT));
    let mut conn = connect(&server);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let done = block_on(async {
        let mut stmt = conn.prepare(SQL).await?;
        stmt.query_each((), move |row| {
            sink.lock().unwrap().push(row.get::<i32>(0)?);
            Ok(ControlFlow::Continue(()))
        })
        .await
    })
    .unwrap();
    assert_eq!((done.rows, done.finished), (50, true));
    assert_eq!(*seen.lock().unwrap(), (0..50).collect::<Vec<_>>());
    drop(conn);
    server.verify();

    // largada na 3a linha: a funcao nao e mais chamada e nada e confirmado
    let server = FakeServer::new(read(OP_ROLLBACK));
    let mut conn = connect(&server);
    let mut stmt = block_on(conn.prepare(SQL)).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let (counter, gate) = (calls.clone(), release.clone());
    let mut reading = stmt.query_each((), move |_| {
        if counter.fetch_add(1, Ordering::SeqCst) == 2 {
            while !gate.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(ControlFlow::Continue(()))
    });
    assert!(poll_once(&mut reading).is_pending());
    wait_for("3a linha", || calls.load(Ordering::SeqCst) == 3);
    drop(reading);
    release.store(true, Ordering::SeqCst);
    drop(stmt);
    drop(conn);
    server.verify();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

/// `panic` na funcao: quem espera recebe erro, a conexao fica inutilizada e nada trava.
#[test]
fn a_panic_on_the_connection_thread_reaches_the_caller_as_an_error() {
    let steps = chain(vec![
        prepared(true, ISC_INFO_SQL_STMT_SELECT),
        vec![
            Step::Skip,
            Step::Send(join(&[ok(1), rows(0..2, false)])),
            Step::Expect(join(&[free(1), end(OP_ROLLBACK)])),
            Step::Send(ok(2)),
            Step::Closed,
        ],
    ]);
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let mut stmt = block_on(conn.prepare(SQL)).unwrap();
    let e = block_on(stmt.query_each((), |_| panic!("de proposito (teste)"))).unwrap_err();
    assert!(matches!(e, Error::IoError(_)), "{e:?}");
    drop(stmt);
    assert!(conn.is_broken());
    assert!(block_on(conn.execute_batch("DROP TABLE T")).is_err());
    drop(conn);
    server.verify();
}

// ---- prazos e encerramento ----

/// Servidor mudo e ninguem mais esperando: o socket e derrubado no prazo.
#[test]
fn an_abandoned_operation_on_a_mute_server_is_cut_in_the_deadline() {
    let steps = vec![Step::Expect(begin()), Step::Pause(Duration::from_millis(1500))];
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    let mut command = conn.execute_batch("A");
    assert!(poll_once(&mut command).is_pending());
    thread::sleep(Duration::from_millis(50));
    let abandoned = Instant::now();
    drop(command);
    assert!(!conn.is_broken());
    let e = block_on(conn.execute_batch("B")).unwrap_err();
    let waited = abandoned.elapsed();
    assert!(waited >= LIMIT - Duration::from_millis(30) && waited < LIMIT * 2, "{waited:?}");
    assert!(matches!(e, Error::IoError(_)), "{e:?}");
    assert!(conn.is_broken());
}

/// Quem ainda espera nao e interrompido pelo prazo de abandono.
#[test]
fn an_operation_someone_waits_for_is_never_cut() {
    let steps = vec![
        Step::Expect(begin()),
        Step::Pause(LIMIT * 2),
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(immediate(TRANS, "A")),
        Step::Send(ok(1)),
        Step::Expect(end(OP_COMMIT)),
        Step::Send(ok(1)),
    ];
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    block_on(conn.execute_batch("A")).unwrap();
    drop(conn);
    server.verify();
}

/// `connect` largado contra um servidor que aceita e nunca responde: o socket e fechado no prazo.
#[test]
fn an_abandoned_connect_closes_the_socket_in_the_deadline() {
    use std::io::Read;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut opening = ConnectionAsync::open_for_test(&format!("firebird://u:p@127.0.0.1:{port}/db"), LIMIT);
    assert!(poll_once(&mut opening).is_pending());
    let (mut socket, _) = listener.accept().unwrap();
    let abandoned = Instant::now();
    drop(opening);
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buffer = [0u8; 4096];
    loop {
        match socket.read(&mut buffer) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "o socket ficou aberto");
                break;
            }
        }
    }
    assert!(abandoned.elapsed() < LIMIT * 3, "{:?}", abandoned.elapsed());
}

/// Soltar a conexao volta na hora; `close` so depois da resposta do servidor.
#[test]
fn dropping_returns_at_once_and_close_waits_for_the_server() {
    let detach = join(&[u32b(OP_DETACH), u32b(0)]);
    let steps = || {
        vec![Step::Expect(detach.clone()), Step::Pause(Duration::from_millis(150)), Step::Send(ok(1))]
    };
    let server = FakeServer::new(steps());
    let conn = connect(&server);
    let started = Instant::now();
    drop(conn);
    assert!(started.elapsed() < Duration::from_millis(50), "{:?}", started.elapsed());
    server.verify();

    let server = FakeServer::new(steps());
    let conn = connect(&server);
    let started = Instant::now();
    block_on(conn.close()).unwrap();
    assert!(started.elapsed() >= Duration::from_millis(140), "{:?}", started.elapsed());
    server.verify();
}

/// `close` com transacao esquecida: desfaz antes do detach (com ela aberta o servidor o recusa).
#[test]
fn close_ends_what_was_left_open() {
    let steps = vec![
        Step::Skip,
        Step::Send(response(TRANS as u32, &[])),
        Step::Expect(end(OP_ROLLBACK)),
        Step::Send(ok(1)),
        Step::Expect(join(&[u32b(OP_DETACH), u32b(0)])),
        Step::Send(ok(1)),
    ];
    let server = FakeServer::new(steps);
    let mut conn = connect(&server);
    std::mem::forget(block_on(conn.transaction()).unwrap());
    block_on(conn.close()).unwrap();
    server.verify();
}

// ---- Send ----

fn assert_send<T: Send>(value: T) -> T {
    value
}

/// So compila se for verdade: as futures servem para um executor de varias threads, inclusive com
/// parametros emprestados e `&[&dyn ToSqlParam]`.
#[test]
fn every_future_can_move_between_threads() {
    async fn everything(mut conn: ConnectionAsync) -> Result<(), Error> {
        let (id, name) = (1i32, String::from("a"));
        conn.execute("X", (id, &name[..])).await?;
        conn.execute("X", &[&id as &dyn ToSqlParam, &&name[..]][..]).await?;
        conn.execute("X", &[Param::Long(1)][..]).await?;
        let mut stmt = conn.prepare("X").await?;
        let list: Vec<&dyn ToSqlParam> = vec![&id];
        stmt.query(&list[..]).await?.count();
        stmt.query_map((id,), |row| row.get::<i32>(0)).await?.count();
        stmt.query_each((id,), |_| Ok(ControlFlow::Break(()))).await?;
        stmt.execute_many([(1,), (2,)]).await?;
        drop(stmt);
        let mut trans = conn.transaction().await?;
        trans.prepare("X").await?.execute((id,)).await?;
        trans.rollback().await?;
        drop(trans);
        conn.hold_snapshot().await?;
        conn.commit().await?;
        conn.close().await
    }
    async fn pooled(pool: Arc<ConnectionPoolAsync>) -> Result<(), Error> {
        pool.get().await?.execute_batch("X").await
    }
    let server = FakeServer::new(Vec::new());
    let conn = connect(&server);
    drop(assert_send(everything(conn)));
    server.verify();
    let pool = pool_of(1, |_| ok(1));
    drop(assert_send(pooled(pool)));
    // com funcao que nao e Send a future tambem nao e, mas continua servindo
    let server = FakeServer::new(chain(vec![prepared(true, ISC_INFO_SQL_STMT_SELECT), vec![Step::Expect(join(&[free(2), end(OP_ROLLBACK)])), Step::Send(ok(2))]]));
    let mut conn = connect(&server);
    let mut stmt = block_on(conn.prepare(SQL)).unwrap();
    let local = std::rc::Rc::new(1);
    drop(stmt.query_map((), move |_| Ok(*local)));
    drop(stmt);
    drop(conn);
    server.verify();
}

// ---- pool ----

/// Pool cujas conexoes recebem os bytes de `answers(n)`, para a n-esima aberta.
fn pool_with(options: PoolOptions, delay: Duration, answers: impl Fn(usize) -> Vec<u8> + Send + Sync + 'static) -> (Arc<ConnectionPoolAsync>, Arc<AtomicUsize>) {
    let opened = Arc::new(AtomicUsize::new(0));
    let counter = opened.clone();
    let connector: Connector = Arc::new(move |_| {
        let bytes = answers(counter.fetch_add(1, Ordering::SeqCst));
        ConnectionAsync::start_for_test(LIMIT, move || {
            thread::sleep(delay);
            Ok(crate::connection::tests_tx::connection(bytes))
        })
    });
    let pool = block_on(ConnectionPoolAsync::with_connector("firebird://u:p@h/db", options, connector)).unwrap();
    (pool, opened)
}
fn pool_of(max: usize, answers: impl Fn(usize) -> Vec<u8> + Send + Sync + 'static) -> Arc<ConnectionPoolAsync> {
    pool_with(PoolOptions::new().max_size(max), Duration::ZERO, answers).0
}
fn returned(pool: &ConnectionPoolAsync) {
    wait_for("devolucao ao pool", || pool.in_use_count() == 0);
}

#[test]
fn the_pool_reuses_connections_and_never_exceeds_the_maximum() {
    let (pool, opened) = pool_with(PoolOptions::new().max_size(3), Duration::from_millis(20), |_| Vec::new());
    let busy = Arc::new(AtomicUsize::new(0));
    thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| {
                for _ in 0..5 {
                    let guard = block_on(pool.get()).unwrap();
                    assert!(busy.fetch_add(1, Ordering::SeqCst) < 3);
                    assert!(pool.total_count() <= 3);
                    thread::sleep(Duration::from_millis(1));
                    busy.fetch_sub(1, Ordering::SeqCst);
                    drop(guard);
                }
            });
        }
    });
    returned(&pool);
    assert!(opened.load(Ordering::SeqCst) <= 3, "{opened:?}");
    assert_eq!(pool.available_count(), opened.load(Ordering::SeqCst));
}

/// Quem chegou primeiro e atendido primeiro, e o prazo vence sem runtime nenhum.
#[test]
fn waiting_is_fair_and_ends_in_the_deadline() {
    let (pool, _) = pool_with(PoolOptions::new().max_size(1).acquire_timeout(1), Duration::ZERO, |_| Vec::new());
    let guard = block_on(pool.get()).unwrap();
    let started = Instant::now();
    assert!(matches!(block_on(pool.get()), Err(Error::PoolTimeout)));
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(990) && waited < Duration::from_millis(1500), "{waited:?}");

    let (mut first, mut second) = (pool.get(), pool.get());
    assert!(poll_once(&mut first).is_pending());
    assert!(poll_once(&mut second).is_pending());
    drop(guard);
    let guard = block_on(first).unwrap();
    assert!(poll_once(&mut second).is_pending());
    drop(guard);
    drop(block_on(second).unwrap());
    returned(&pool);
}

/// `get` largado na fila, ja atendido, na abertura e na validacao: a vaga sempre volta.
#[test]
fn an_abandoned_get_gives_its_slot_back() {
    // na fila, e ja atendido mas sem retirar
    let pool = pool_of(1, |_| Vec::new());
    let guard = block_on(pool.get()).unwrap();
    let (mut queued, mut granted, mut last) = (pool.get(), pool.get(), pool.get());
    for waiting in [&mut queued, &mut granted, &mut last] {
        assert!(poll_once(waiting).is_pending());
    }
    drop(queued);
    drop(guard);
    wait_for("vaga entregue", || pool.available_count() == 1);
    drop(granted);
    drop(block_on(last).unwrap());
    returned(&pool);

    // na abertura
    let (pool, opened) = pool_with(PoolOptions::new().max_size(1), Duration::from_millis(80), |_| Vec::new());
    let mut opening = pool.get();
    assert!(poll_once(&mut opening).is_pending());
    drop(opening);
    assert_eq!(pool.in_use_count(), 0);
    drop(block_on(pool.get()).unwrap());
    assert_eq!(opened.load(Ordering::SeqCst), 2);
    returned(&pool);

    // na validacao, com o servidor mudo: solta no prazo
    let options = PoolOptions::new().max_size(1).validate(true);
    let (pool, _) = pool_with(options, Duration::ZERO, |_| Vec::new());
    drop(block_on(pool.get()).unwrap());
    returned(&pool);
    let mut validating = pool.get();
    assert!(poll_once(&mut validating).is_pending());
    thread::sleep(Duration::from_millis(50));
    drop(validating);
    returned(&pool);
    assert_eq!(pool.available_count(), 0, "a conexao cortada nao volta");
}

/// O que ficou aberto e desfeito ANTES de a conexao ser oferecida; rollback recusado ou servidor
/// mudo a descartam. Em todos os casos a vaga volta e soltar nao espera.
#[test]
fn a_returned_connection_is_clean_or_discarded() {
    let begun = || response(TRANS as u32, &[]);
    let cases = [
        ("confirmado", join(&[begun(), ok(1), response(9, &[])]), 1),
        ("recusado", join(&[begun(), response(0, &gds_error())]), 0),
        ("mudo", begun(), 0),
    ];
    thread::scope(|scope| {
        for (name, bytes, kept) in cases {
            scope.spawn(move || {
                let pool = pool_of(1, move |_| bytes.clone());
                let mut guard = block_on(pool.get()).unwrap();
                std::mem::forget(block_on(guard.transaction()).unwrap());
                let started = Instant::now();
                drop(guard);
                assert!(started.elapsed() < Duration::from_millis(50), "{name}: soltar esperou");
                returned(&pool);
                assert!(started.elapsed() < Duration::from_millis(2700), "{name}: {:?}", started.elapsed());
                assert_eq!(pool.available_count(), kept, "{name}");
            });
        }
    });
}

#[test]
fn broken_invalidated_and_expired_connections_are_not_reused() {
    let options = PoolOptions::new().max_size(2).connection_lifetime(1);
    let (pool, opened) = pool_with(options, Duration::ZERO, |_| Vec::new());
    let opened = move || opened.load(Ordering::SeqCst);
    let mut guard = block_on(pool.get()).unwrap();
    // servidor mudo + operacao largada: cortada
    let mut command = guard.execute_batch("A");
    assert!(poll_once(&mut command).is_pending());
    thread::sleep(Duration::from_millis(50));
    drop(command);
    drop(guard);
    returned(&pool);
    assert_eq!((pool.available_count(), opened()), (0, 1));
    // invalidada enquanto emprestada
    let guard = block_on(pool.get()).unwrap();
    pool.invalidate();
    drop(guard);
    returned(&pool);
    assert_eq!((pool.available_count(), opened()), (0, 2));
    // boa: reaproveitada, ate vencer o tempo de vida
    for _ in 0..2 {
        drop(block_on(pool.get()).unwrap());
        returned(&pool);
        assert_eq!((pool.available_count(), opened()), (1, 3));
    }
    thread::sleep(Duration::from_millis(1100));
    drop(block_on(pool.get()).unwrap());
    assert_eq!(opened(), 4);
    returned(&pool);
    // `take` tira do pool e devolve a vaga
    let taken = block_on(pool.get()).unwrap().take();
    assert_eq!((pool.available_count(), pool.in_use_count()), (0, 0));
    drop(taken);
}

#[test]
fn a_closed_pool_answers_everyone() {
    let pool = pool_of(1, |_| Vec::new());
    let guard = block_on(pool.get()).unwrap();
    let mut waiting = pool.get();
    assert!(poll_once(&mut waiting).is_pending());
    pool.close();
    assert!(matches!(block_on(waiting), Err(Error::PoolError(_))));
    assert!(matches!(block_on(pool.get()), Err(Error::PoolError(_))));
    drop(guard);
    returned(&pool);
    assert_eq!(pool.available_count(), 0);
}

#[test]
fn a_failed_open_reports_the_error_and_frees_the_slot() {
    let connector: Connector =
        Arc::new(|_| ConnectionAsync::start_for_test(LIMIT, || Err(Error::PoolError("sem servidor".into()))));
    let with_minimum = PoolOptions::new().min_size(1);
    assert!(block_on(ConnectionPoolAsync::with_connector("x", with_minimum, connector.clone())).is_err());
    let pool = block_on(ConnectionPoolAsync::with_connector("x", PoolOptions::new().max_size(1), connector)).unwrap();
    for _ in 0..2 {
        assert!(matches!(block_on(pool.get()), Err(Error::PoolError(m)) if m == "sem servidor"));
        assert_eq!(pool.in_use_count(), 0);
    }
}
