//! Versao assincrona contra um servidor de verdade (ver `tests_vivos`), em tokio e no `block_on`
//! dos testes.

use crate::tests_async::block_on;
use crate::tests_vivos::{TestDb, slow_line};
use crate::{Connection, ConnectionAsync, ConnectionPoolAsync, Error, PoolOptions, ToSqlParam};
use std::future::Future;
use std::ops::ControlFlow::Continue;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::thread;
use std::time::{Duration, Instant};

const NUMBERS: &str = "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN \
    WHILE (I < 3000) DO BEGIN I = I + 1; INSERT INTO NUMEROS VALUES (:I); END END";
/// Transacoes e statements desta conexao alem dos da propria consulta, e outras conexoes no banco.
const LEFT_OPEN: &str = "SELECT \
    (SELECT COUNT(*) FROM MON$TRANSACTIONS WHERE MON$ATTACHMENT_ID = CURRENT_CONNECTION AND MON$TRANSACTION_ID <> CURRENT_TRANSACTION), \
    (SELECT COUNT(*) FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = CURRENT_CONNECTION AND MON$TRANSACTION_ID IS DISTINCT FROM CURRENT_TRANSACTION), \
    (SELECT COUNT(*) FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID <> CURRENT_CONNECTION AND MON$SYSTEM_FLAG = 0) \
    FROM RDB$DATABASE";

async fn left_open(conn: &mut ConnectionAsync) -> (i64, i64, i64) {
    let mut stmt = conn.prepare(LEFT_OPEN).await.unwrap();
    let mut rows = stmt.query_map((), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).await.unwrap();
    rows.next().unwrap().unwrap()
}

fn number(conn: &mut Connection, sql: &str) -> i64 {
    conn.prepare(sql).unwrap().query(()).unwrap().next().unwrap().get(0).unwrap()
}

/// As outras conexoes do banco somem em pouco tempo.
fn wait_alone(conn: &mut Connection) {
    let started = Instant::now();
    let others = "SELECT COUNT(*) FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID <> CURRENT_CONNECTION AND MON$SYSTEM_FLAG = 0";
    while number(conn, others) > 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "sobrou conexao no servidor");
        thread::sleep(Duration::from_millis(50));
    }
}

fn runtime(threads: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_time().build().unwrap()
}

/// O caminho normal: os mesmos valores da sincrona, por todos os metodos, nos dois executores.
async fn everyday_use(url: String, table: &str) {
    let mut conn = ConnectionAsync::connect(&url).await.unwrap();
    let insert = format!("INSERT INTO {table} (ID, V) VALUES (?, ?)");
    let (id, text) = (1i32, "um \u{e7}");
    let list: [&dyn ToSqlParam; 2] = [&id, &text];
    conn.execute(&insert, &list[..]).await.unwrap();
    let mut stmt = conn.prepare(&insert).await.unwrap();
    let done = stmt.execute_many((2..=2000).map(|i| (i, "lote"))).await.unwrap();
    assert_eq!(done.affected.len(), 1999);
    let e = stmt.execute((1, "repetida")).await.unwrap_err();
    assert!(matches!(e, Error::FirebirdError(_)), "{e:?}");
    drop(stmt);

    let sql = format!("SELECT ID, V FROM {table} WHERE ID <= CAST(? AS INTEGER) ORDER BY ID");
    let mut stmt = conn.prepare(&sql).await.unwrap();
    assert_eq!(stmt.column_names(), ["ID", "V"]);
    for limit in [0, 1, 1000, 1001, 2000] {
        let expected: Vec<(i32, String)> =
            (1..=limit).map(|i| (i, if i == 1 { text.to_owned() } else { "lote".to_owned() })).collect();
        let rows = stmt.query((limit,)).await.unwrap();
        assert!(rows.map(|r| (r.get(0).unwrap(), r.get(1).unwrap())).eq(expected.iter().cloned()));
        let rows = stmt.query_map((limit,), |r| Ok((r.get(0)?, r.get(1)?))).await.unwrap();
        assert!(rows.map(Result::unwrap).eq(expected.iter().cloned()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let end = stmt.query_each((limit,), move |r| {
            sink.lock().unwrap().push((r.get(0)?, r.get(1)?));
            Ok(Continue(()))
        });
        assert_eq!(end.await.unwrap().rows, limit as usize);
        assert_eq!(*seen.lock().unwrap(), expected);
    }
    drop(stmt);

    let mut trans = conn.transaction().await.unwrap();
    let mut delete = trans.prepare(&format!("DELETE FROM {table} WHERE ID > ?")).await.unwrap();
    delete.execute((1000,)).await.unwrap();
    assert_eq!(delete.affected_rows(), Some(1000));
    drop(delete);
    trans.rollback().await.unwrap();
    drop(trans);
    let mut trans = conn.transaction().await.unwrap();
    trans.execute(&format!("DELETE FROM {table} WHERE ID > ?"), (1500,)).await.unwrap();
    trans.commit().await.unwrap();
    drop(trans);
    let mut rows = conn.prepare(&format!("SELECT COUNT(*) FROM {table}")).await.unwrap();
    assert_eq!(rows.query(()).await.unwrap().next().unwrap().get::<i64>(0).unwrap(), 1500);
    drop(rows);
    let (transactions, statements, _) = left_open(&mut conn).await;
    assert_eq!((transactions, statements), (0, 0));
    conn.close().await.unwrap();
}

#[test]
fn vivo_async_everyday_use_in_tokio_and_without_a_runtime() {
    let Some(db) = TestDb::new("async_uso") else { return };
    let mut conn = db.connect("");
    for table in ["A", "B"] {
        conn.execute_batch(&format!("CREATE TABLE {table} (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(20))")).unwrap();
    }
    let runtime = runtime(2);
    let task = runtime.spawn(everyday_use(db.url("socket_timeout=20"), "A"));
    block_on(everyday_use(db.url("compress=true"), "B"));
    runtime.block_on(task).unwrap();
    // `close` so responde depois do desligamento: nao precisa esperar.
    assert_eq!(number(&mut conn, "SELECT COUNT(*) FROM MON$ATTACHMENTS WHERE MON$SYSTEM_FLAG = 0"), 1);
}

/// Espera `future` por `after` e a larga. Sem runtime: cutuca uma vez e dorme.
async fn cut<F: Future>(tokio: bool, after: Duration, future: F) -> Option<F::Output> {
    if tokio {
        return tokio::time::timeout(after, future).await.ok();
    }
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    let _ = future.as_mut().poll(&mut context);
    thread::sleep(after);
    None
}

/// Larga cada operacao em varios momentos (a linha leva 4 ms ou mais por ida e volta) e usa a
/// conexao em seguida: no servidor nao pode sobrar transacao nem statement, e a gravacao numa
/// transacao explicita e inteira ou nenhuma.
async fn abandon_everything(url: String, tokio: bool) {
    let mut conn = ConnectionAsync::connect(&url).await.unwrap();
    let clean = (0, 0);
    let select = "SELECT N, 'v' || N FROM NUMEROS";
    let mut cuts = 0;
    for step in 0..26u64 {
        let after = Duration::from_micros(step * 600);
        let what = format!("tokio={tokio}, largada em {after:?}");
        cuts += cut(tokio, after, conn.prepare(select)).await.is_none() as u32;
        cuts += cut(tokio, after, conn.execute_batch("UPDATE NUMEROS SET N = N WHERE N < 5")).await.is_none() as u32;
        cuts += cut(tokio, after, conn.transaction()).await.is_none() as u32;
        let (transactions, statements, _) = left_open(&mut conn).await;
        assert_eq!((transactions, statements), clean, "prepare, execute e transaction; {what}");

        let mut stmt = conn.prepare(select).await.unwrap();
        cuts += cut(tokio, after, stmt.query(())).await.is_none() as u32;
        let counter = Arc::new(AtomicUsize::new(0));
        let seen = counter.clone();
        let reading = stmt.query_each((), move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(Continue(()))
        });
        cuts += cut(tokio, after, reading).await.is_none() as u32;
        // o mesmo statement continua servindo
        assert_eq!(stmt.query(()).await.unwrap().count(), 3000, "{what}");
        let calls = counter.load(Ordering::SeqCst);
        assert!(calls <= 3000, "{what}: {calls}");
        drop(stmt);

        let mut trans = conn.transaction().await.unwrap();
        let pair = "INSERT INTO PARES (A) VALUES (?)";
        trans.execute(pair, (step as i32,)).await.unwrap();
        trans.execute(pair, (step as i32,)).await.unwrap();
        cuts += cut(tokio, after, trans.commit()).await.is_none() as u32;
        drop(trans);
        let mut trans = conn.transaction().await.unwrap();
        trans.execute(pair, (-1,)).await.unwrap();
        cuts += cut(tokio, after, trans.rollback()).await.is_none() as u32;
        drop(trans);
        let (transactions, statements, _) = left_open(&mut conn).await;
        assert_eq!((transactions, statements), clean, "query, query_each, commit e rollback; {what}");
        assert!(!conn.is_broken());
    }
    assert!(cuts > 60, "quase nada foi largado: {cuts}");
    conn.close().await.unwrap();
}

#[test]
fn vivo_async_abandoned_futures_leave_nothing_open() {
    let Some(db) = TestDb::new("async_largadas") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE NUMEROS (N INTEGER)").unwrap();
    conn.execute_batch("CREATE TABLE PARES (A INTEGER)").unwrap();
    conn.execute_batch(NUMBERS).unwrap();
    let runtime = runtime(2);
    let line = slow_line(Duration::from_millis(2));
    // As duas alteram as mesmas linhas, mas `UPDATE ... SET N = N` espera a outra e segue.
    let task = runtime.spawn(abandon_everything(db.url_through(&line, ""), true));
    block_on(abandon_everything(db.url_through(&line, "compress=true"), false));
    runtime.block_on(task).unwrap();
    assert_eq!(number(&mut conn, "SELECT COUNT(*) FROM PARES WHERE A < 0"), 0);
    let broken = "SELECT COUNT(*) FROM (SELECT A FROM PARES GROUP BY A HAVING MOD(COUNT(*), 2) <> 0)";
    assert_eq!(number(&mut conn, broken), 0);

    // `connect` largado em cada fase (TCP, autenticacao, attach)
    runtime.block_on(async {
        for step in 0..40u64 {
            let _ = tokio::time::timeout(Duration::from_millis(step * 2), ConnectionAsync::connect(&db.url_through(&line, ""))).await;
        }
    });
    wait_alone(&mut conn);
}

/// Muitas tarefas, poucas conexoes: cada tarefa grava um par de linhas numa transacao e uma parte
/// delas desiste no meio, esquece de confirmar ou solta a conexao com um comando em andamento.
#[test]
fn vivo_async_pool_with_many_tasks() {
    const TASKS: i32 = 500;
    let Some(db) = TestDb::new("async_pool") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE PARES (A INTEGER, FEITO INTEGER)").unwrap();
    let runtime = runtime(4);
    let (confirmed, held) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
    let options = PoolOptions::new().max_size(50).acquire_timeout(30).validate(true);
    let pool = runtime.block_on(ConnectionPoolAsync::new(&db.url(""), options)).unwrap();
    let tasks: Vec<_> = (0..TASKS)
        .map(|task| {
            let (pool, confirmed, held) = (pool.clone(), confirmed.clone(), held.clone());
            runtime.spawn(async move {
                let mut conn = pool.get().await?;
                assert!(held.fetch_add(1, Ordering::SeqCst) < 50);
                let work = async {
                    let mut trans = conn.transaction().await?;
                    let mut stmt = trans.prepare("INSERT INTO PARES (A, FEITO) VALUES (?, ?)").await?;
                    stmt.execute((task, 1)).await?;
                    stmt.execute((task, 2)).await?;
                    drop(stmt);
                    if task % 5 != 0 {
                        trans.commit().await?;
                    }
                    Ok::<_, Error>(())
                };
                if task % 3 == 0 {
                    let _ = tokio::time::timeout(Duration::from_millis(task as u64 % 23), work).await;
                } else {
                    work.await?;
                    if task % 5 != 0 {
                        confirmed.lock().unwrap().push(task);
                    }
                }
                held.fetch_sub(1, Ordering::SeqCst);
                Ok::<_, Error>(())
            })
        })
        .collect();
    runtime.block_on(async {
        for task in tasks {
            task.await.unwrap().unwrap();
        }
    });
    let started = Instant::now();
    while pool.in_use_count() > 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "{} vagas presas", pool.in_use_count());
        thread::sleep(Duration::from_millis(5));
    }
    let half = "SELECT COUNT(*) FROM (SELECT A FROM PARES GROUP BY A HAVING COUNT(*) <> 2)";
    assert_eq!(number(&mut conn, half), 0, "transacao pela metade");
    assert_eq!(number(&mut conn, "SELECT COUNT(*) FROM PARES WHERE MOD(A, 5) = 0"), 0, "gravou sem commit");
    let stored: Vec<i32> = conn.prepare("SELECT DISTINCT A FROM PARES").unwrap().query(()).unwrap().map(|r| r.get(0).unwrap()).collect();
    let confirmed = confirmed.lock().unwrap();
    assert!(confirmed.len() > 200 && confirmed.iter().all(|task| stored.contains(task)));
    // Nada ficou aberto nas conexoes paradas.
    let others = "SELECT COUNT(*) FROM MON$TRANSACTIONS T JOIN MON$ATTACHMENTS A ON A.MON$ATTACHMENT_ID = T.MON$ATTACHMENT_ID \
                  WHERE A.MON$SYSTEM_FLAG = 0 AND T.MON$ATTACHMENT_ID <> CURRENT_CONNECTION";
    assert_eq!(number(&mut conn, others), 0);
    let attached = number(&mut conn, "SELECT COUNT(*) FROM MON$ATTACHMENTS WHERE MON$SYSTEM_FLAG = 0") - 1;
    eprintln!("{attached} conexoes para {TASKS} tarefas");
    assert_eq!(attached, pool.available_count() as i64);
    assert!((1..=50).contains(&attached));
    pool.close();
    wait_alone(&mut conn);
}

/// Com UMA thread para tudo, uma consulta demorada e uma abertura de conexao nao param o relogio.
#[test]
fn vivo_async_never_blocks_the_runtime() {
    let Some(db) = TestDb::new("async_relogio") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE NUMEROS (N INTEGER)").unwrap();
    conn.execute_batch(NUMBERS).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async {
        let worst = Arc::new(Mutex::new(Duration::ZERO));
        let gap = worst.clone();
        let clock = tokio::spawn(async move {
            loop {
                let before = Instant::now();
                tokio::time::sleep(Duration::from_millis(2)).await;
                let mut gap = gap.lock().unwrap();
                *gap = before.elapsed().max(*gap);
            }
        });
        let started = Instant::now();
        let mut conn = ConnectionAsync::connect(&db.url("")).await.unwrap();
        let mut stmt = conn.prepare("SELECT COUNT(*) FROM NUMEROS A CROSS JOIN NUMEROS B WHERE A.N + B.N > 0").await.unwrap();
        assert_eq!(stmt.query(()).await.unwrap().next().unwrap().get::<i64>(0).unwrap(), 9_000_000);
        let total = started.elapsed();
        clock.abort();
        let worst = *worst.lock().unwrap();
        eprintln!("consulta de {total:?}; maior parada do runtime {worst:?}");
        assert!(total > Duration::from_millis(300) && worst < total / 4, "{total:?}, {worst:?}");
    });
}
