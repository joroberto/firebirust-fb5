//! Testes contra um servidor Firebird de verdade, num banco criado e apagado por cada teste.
//!
//! So rodam com `FIREBIRD_TEST_HOST=servidor:porta`; `FIREBIRD_TEST_DIR` e a pasta do banco NO
//! servidor (padrao `/tmp`), `ISC_USER` e `ISC_PASSWORD` sao o usuario e a senha.

use crate::wireprotocol::{NEWEST_PROTOCOL, OLDEST_PROTOCOL};
use crate::{BatchPhase, BatchTransaction, CellValue, Connection, Error, IsolationLevel, PFLAG_COMPRESS, Param, TransactionOptions};
use std::env;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::ops::ControlFlow::{Break, Continue};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) struct TestDb {
    name: String,
    url: String,
}

impl TestDb {
    /// `None` = nenhum servidor de teste configurado: o teste nao tem o que fazer.
    pub(crate) fn new(name: &str) -> Option<TestDb> {
        let Ok(host) = env::var("FIREBIRD_TEST_HOST") else {
            eprintln!("{name}: sem FIREBIRD_TEST_HOST, nada foi testado");
            return None;
        };
        let or = |key: &str, default: &str| env::var(key).unwrap_or_else(|_| default.to_owned());
        let url = format!(
            "firebird://{}:{}@{host}{}/zz_firebirust_{name}_{}.fdb",
            urlencoding::encode(&or("ISC_USER", "sysdba")),
            urlencoding::encode(&or("ISC_PASSWORD", "masterkey")),
            or("FIREBIRD_TEST_DIR", "/tmp"),
            std::process::id(),
        );
        Connection::create_database(&url).expect("criar o banco de teste");
        Some(TestDb { name: name.to_owned(), url })
    }

    pub(crate) fn url(&self, options: &str) -> String {
        format!("{}?{options}", self.url)
    }

    /// O mesmo banco, passando por um intermediario.
    pub(crate) fn url_through(&self, address: &str, options: &str) -> String {
        self.url(options).replace(&format!("@{}/", test_host()), &format!("@{address}/"))
    }

    pub(crate) fn connect(&self, options: &str) -> Connection {
        Connection::connect(&self.url(options)).expect("conectar no banco de teste")
    }
}

fn test_host() -> String {
    env::var("FIREBIRD_TEST_HOST").unwrap()
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // Conexao que o teste deixou aberta impediria a remocao.
        let others = "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID <> CURRENT_CONNECTION AND MON$SYSTEM_FLAG = 0";
        let remove = || {
            let mut conn = Connection::connect(&self.url(""))?;
            let _ = conn.execute(others, ());
            conn.test_drop_database()
        };
        // Logo depois de fechar muitas conexoes o servidor ainda responde "object DATABASE is in use".
        let started = Instant::now();
        while let Err(e) = remove() {
            if started.elapsed() > Duration::from_secs(10) {
                let problem = format!("O BANCO DE TESTE FICOU NO SERVIDOR ({}): {e:?}", self.name);
                assert!(thread::panicking(), "{problem}");
                eprintln!("{problem}");
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Conteudo que muda a cada byte, sem repetir no tamanho dos pedacos.
fn content(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i * 7 + i / 251) as u8).collect()
}

type Blob = Option<Vec<u8>>;

/// BLOB dos dois lados de cada limite (pedaco de 32.000, em linha ate 65.535 contando o cabecalho
/// de cada pedaco, grupo de 256.000), em todos os protocolos, com e sem compressao.
#[test]
fn vivo_blobs_of_every_size_in_every_protocol() {
    let Some(db) = TestDb::new("blobs") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE T (ID INTEGER NOT NULL PRIMARY KEY, B BLOB SUB_TYPE BINARY)").unwrap();
    let sizes = [0, 1, 8190, 31_999, 32_000, 32_001, 32_765, 32_766, 32_767, 32_768, 65_530, 65_531, 65_532, 65_533, 65_535, 65_536, 256_000, 256_001, 1_000_000];
    for (id, size) in sizes.iter().enumerate() {
        conn.execute("INSERT INTO T (ID, B) VALUES (?, ?)", (id as i32, &content(*size)[..])).unwrap();
    }
    conn.execute("INSERT INTO T (ID) VALUES (?)", (sizes.len() as i32,)).unwrap();
    let lengths: Vec<i64> = conn
        .prepare("SELECT OCTET_LENGTH(B) FROM T WHERE B IS NOT NULL ORDER BY ID")
        .unwrap()
        .query_map((), |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(lengths, sizes.map(|s| s as i64), "tamanho gravado");

    thread::scope(|scope| {
        for protocol in OLDEST_PROTOCOL..=NEWEST_PROTOCOL {
            for compress in [false, true] {
                let db = &db;
                scope.spawn(move || {
                    let case = format!("max_protocol={protocol}&compress={compress}");
                    let mut conn = db.connect(&case);
                    let (negotiated, accept_type) = conn.test_negotiated();
                    assert_eq!(negotiated as u32, protocol, "{case}");
                    assert_eq!(accept_type & PFLAG_COMPRESS != 0, compress, "{case}");
                    // SELECT b, b: cada coluna com a sua copia
                    let rows: Vec<(Blob, Blob)> = conn
                        .prepare("SELECT B, B FROM T ORDER BY ID")
                        .unwrap()
                        .query_map((), |r| Ok((r.get(0)?, r.get(1)?)))
                        .unwrap()
                        .map(Result::unwrap)
                        .collect();
                    assert_eq!(rows.len(), sizes.len() + 1, "{case}");
                    for (row, size) in rows.iter().zip(sizes) {
                        let expected = Some(content(size));
                        assert!(row.0 == expected && row.1 == expected, "{case}: BLOB de {size} bytes diferente");
                    }
                    assert_eq!(rows[sizes.len()], (None, None), "{case}");
                    // Gravacao com devolucao (linha unica) nos dois caminhos.
                    let id = 1000 + protocol as i32 * 2 + i32::from(compress);
                    let mut stmt = conn.prepare("INSERT INTO T (ID, B) VALUES (?, ?) RETURNING B").unwrap();
                    for (extra, size) in [(0, 40_000), (100, 300_000)] {
                        let value = content(size);
                        let back: Vec<u8> = stmt.query((id + extra, &value[..])).unwrap().next().unwrap().get(0).unwrap();
                        assert!(back == value, "{case}: BLOB de {size} bytes devolvido diferente");
                    }
                });
            }
        }
    });
}

/// `query_each` contra o servidor: conteudo igual ao do `query` em volta do tamanho do lote, parada
/// no meio, erro no 2o lote, erro da funcao e comando que grava. O statement serve de novo depois
/// de cada caso.
#[test]
fn vivo_query_each_matches_query_and_leaves_nothing_open() {
    let Some(db) = TestDb::new("cada_linha") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE G (N INTEGER)").unwrap();
    conn.execute_batch("CREATE TABLE NUMEROS (N INTEGER)").unwrap();
    conn.execute_batch(
        "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN \
         WHILE (I < 2500) DO BEGIN I = I + 1; INSERT INTO NUMEROS VALUES (:I); END END",
    )
    .unwrap();
    let sql = "SELECT N, 'v' || N FROM NUMEROS WHERE N <= CAST(? AS INTEGER)";
    let user_error = || Error::PoolError("da funcao".to_owned());
    let open_transactions = |conn: &mut Connection| -> i64 {
        let sql = "SELECT COUNT(*) FROM MON$TRANSACTIONS WHERE MON$ATTACHMENT_ID = CURRENT_CONNECTION \
                   AND MON$TRANSACTION_ID <> CURRENT_TRANSACTION";
        conn.prepare(sql).unwrap().query(()).unwrap().next().unwrap().get(0).unwrap()
    };
    for size in [1, 400, 1000] {
        let mut conn = db.connect(&format!("fetch_size={size}"));
        let mut stmt = conn.prepare(sql).unwrap();
        let limits = if size == 1 { vec![0, 1, 2, 5] } else { vec![0, 1, 399, 400, 401, 999, 1000, 1001, 2500] };
        for limit in limits {
            let whole: Vec<(i32, String)> =
                stmt.query_map((limit,), |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
            let mut each = Vec::new();
            let end = stmt
                .query_each((limit,), |r| {
                    each.push((r.get::<i32>(0)?, r.get::<String>(1)?));
                    Ok(Continue(()))
                })
                .unwrap();
            assert_eq!((end.rows, end.finished), (limit as usize, true), "lote {size}");
            assert!(each == whole && each.len() == limit as usize, "lote {size}, {limit} linhas");
            // Parar na metade e usar o mesmo statement de novo.
            let mut seen = 0;
            let end = stmt.query_each((limit,), |_| {
                seen += 1;
                Ok(if seen > limit / 2 { Break(()) } else { Continue(()) })
            });
            let end = end.unwrap();
            assert_eq!((end.rows as i32, end.finished), if limit == 0 { (0, true) } else { (limit / 2 + 1, false) });
            let failed = stmt.query_each((limit,), |_| Err(user_error()));
            assert_eq!(failed.is_err(), limit > 0);
        }
        drop(stmt);

        // Divisao por zero na linha 700: no 2o lote de 400 ou no 1o de 1000, as linhas anteriores chegam antes do erro.
        if size > 1 {
            let mut stmt = conn.prepare("SELECT N, 1 / (700 - N) FROM NUMEROS").unwrap();
            for _ in 0..2 {
                let mut seen = 0;
                let result = stmt.query_each((), |r| {
                    seen = r.get(0)?;
                    Ok(Continue(()))
                });
                assert!(matches!(result, Err(Error::FirebirdError(_))), "{result:?}");
                assert_eq!(seen, 699);
                for stop_at in [1, 699] {
                    let result = stmt.query_each((), |r| {
                        Ok(if r.get::<i32>(0)? == stop_at { Break(()) } else { Continue(()) })
                    });
                    let end = result.unwrap();
                    assert_eq!((end.rows, end.finished), (stop_at as usize, false), "lote {size}");
                }
            }
        }
        assert_eq!(open_transactions(&mut conn), 0, "lote {size}");
    }

    // Grava e devolve: fim confirma, erro da funcao desfaz.
    let count = |conn: &mut Connection| -> i64 {
        conn.prepare("SELECT COUNT(*) FROM G").unwrap().query(()).unwrap().next().unwrap().get(0).unwrap()
    };
    let insert = "INSERT INTO G SELECT 1 FROM RDB$TYPES ROWS 10 RETURNING N";
    let end = conn.prepare(insert).unwrap().query_each((), |_| Ok(Continue(()))).unwrap();
    assert_eq!((end.rows, count(&mut conn)), (10, 10));
    conn.prepare(insert).unwrap().query_each((), |_| Err(user_error())).unwrap_err();
    assert_eq!(count(&mut conn), 10);
    let end = conn.prepare("UPDATE G SET N = 2").unwrap().query_each((), |_| Ok(Continue(()))).unwrap();
    assert_eq!((end.rows, end.finished), (0, true));
    assert_eq!(open_transactions(&mut conn), 0);
}

const EVERY_TYPE: &str = "ID INTEGER NOT NULL PRIMARY KEY, S SMALLINT, I INTEGER, L BIGINT, H INT128, F FLOAT, \
    D DOUBLE PRECISION, DT DATE, TM TIME, TS TIMESTAMP, Z TIMESTAMP WITH TIME ZONE, B BOOLEAN, N NUMERIC(18, 4), \
    C CHAR(6), V VARCHAR(400), X VARCHAR(20) CHARACTER SET OCTETS, T BLOB SUB_TYPE TEXT, R BLOB SUB_TYPE BINARY";

/// Uma linha de cada tipo; algumas colunas nulas, textos com acento, espacos no fim e byte zero.
fn row_of_every_type(id: i32) -> Vec<Param> {
    use chrono::TimeZone;
    let day = chrono::NaiveDate::from_ymd_opt(1900 + id % 200, 1 + id as u32 % 12, 28).unwrap();
    let moment = day.and_hms_micro_opt(id as u32 % 24, 59, 7, 123_400).unwrap();
    let zone: chrono_tz::Tz = "America/Sao_Paulo".parse().unwrap();
    let sign = if id % 2 == 0 { 1 } else { -1 };
    let texts = ["", " ", "fim com espaco  ", "acao: \u{e7}\u{e3}o \u{20ac}", "a\0b", "comum"];
    let text = texts[id as usize % texts.len()];
    let mut row = vec![
        Param::Long(id),
        Param::Short(sign * 32_000),
        Param::Long(i32::from(sign) * (i32::MAX - id)),
        if id % 3 == 0 { Param::Long(-id) } else { Param::Int64(i64::from(sign) * (i64::MAX - i64::from(id))) },
        Param::Int128(i128::from(sign) * (i128::MAX / 3 - i128::from(id))),
        Param::Float(id as f32 / 3.0),
        Param::Double(f64::from(id) / 7.0),
        Param::Date(day),
        Param::Time(moment.time()),
        Param::TimeStamp(moment),
        Param::TimeStampTZ(zone.with_ymd_and_hms(2026, 1 + id as u32 % 12, 15, 12, 0, 0).unwrap()),
        Param::Boolean(id % 2 == 0),
        Param::Decimal(rust_decimal::Decimal::new(i64::from(sign) * i64::from(id) * 12_345, 4)),
        Param::Text(["", "ab", "cd  ", "sextos"][id as usize % 4].into()),
        Param::Text(text.into()),
        Param::Blob(vec![0, 255, id as u8]),
        Param::Text(text.repeat(id as usize % 50)),
        Param::Blob(content(id as usize * 37 % 3000)),
    ];
    let null = 1 + id as usize % (row.len() - 1);
    row[null] = Param::Null;
    row
}

/// O lote nativo grava o mesmo que a gravacao linha a linha, em todos os tipos. A comparacao e do
/// servidor. Protocolo 15 = sem lote nativo.
#[test]
fn vivo_execute_many_stores_the_same_as_one_row_at_a_time() {
    let Some(db) = TestDb::new("lote") else { return };
    let mut conn = db.connect("");
    let columns: Vec<&str> = EVERY_TYPE.split(", ").filter_map(|c| c.trim_start().split(' ').next()).filter(|c| *c != "4)").collect();
    let insert = |table: &str| format!("INSERT INTO {table} ({}) VALUES ({})", columns.join(", "), vec!["?"; columns.len()].join(", "));
    let rows: Vec<Vec<Param>> = (0..600).map(row_of_every_type).collect();
    assert_eq!(rows[0].len(), columns.len());

    let cases = ["max_protocol=15", "max_protocol=16", "max_protocol=17&compress=true", "max_protocol=19", "compress=true"];
    conn.execute_batch(&format!("CREATE TABLE UMA ({EVERY_TYPE})")).unwrap();
    for i in 0..cases.len() {
        conn.execute_batch(&format!("CREATE TABLE LOTE{i} ({EVERY_TYPE})")).unwrap();
    }
    {
        let mut trans = conn.transaction().unwrap();
        let mut stmt = trans.prepare(&insert("UMA")).unwrap();
        for row in &rows {
            stmt.query(&row[..]).unwrap();
        }
        drop(stmt);
        trans.commit().unwrap();
    }
    thread::scope(|scope| {
        for (i, options) in cases.iter().enumerate() {
            let (db, rows, insert, columns) = (&db, &rows, &insert, &columns);
            scope.spawn(move || {
                let mut conn = db.connect(options);
                let mut stmt = conn.prepare(&insert(&format!("LOTE{i}"))).unwrap();
                let summary = stmt.execute_many(rows.iter().map(|r| &r[..])).unwrap_or_else(|e| panic!("{options}: {e:?}"));
                assert_eq!(summary.affected, vec![Some(1); rows.len()], "{options}");
                assert!(summary.cleanup_error.is_none(), "{options}");
                drop(stmt);
                let same: Vec<String> = columns
                    .iter()
                    .map(|c| match *c {
                        // BLOB compara pelo conteudo; texto, tambem pelo tamanho (espacos no fim)
                        "T" | "R" => format!("CAST(A.{c} AS VARBINARY(8000)) IS NOT DISTINCT FROM CAST(B.{c} AS VARBINARY(8000)) AND OCTET_LENGTH(A.{c}) IS NOT DISTINCT FROM OCTET_LENGTH(B.{c})"),
                        "C" | "V" | "X" => format!("A.{c} IS NOT DISTINCT FROM B.{c} AND OCTET_LENGTH(A.{c}) IS NOT DISTINCT FROM OCTET_LENGTH(B.{c})"),
                        _ => format!("A.{c} IS NOT DISTINCT FROM B.{c}"),
                    })
                    .collect();
                for (c, condition) in columns.iter().zip(&same) {
                    let sql = format!("SELECT COUNT(*) FROM UMA A JOIN LOTE{i} B ON B.ID = A.ID WHERE {condition}");
                    let equal: i64 = conn.prepare(&sql).unwrap().query(()).unwrap().next().unwrap().get(0).unwrap();
                    assert_eq!(equal, rows.len() as i64, "{options}: coluna {c} diferente");
                }
            });
        }
    });
}

/// Lotes que passam do limite de um envio e de uma execucao; linha recusada; transacao de quem
/// chamou; o statement serve de novo depois de cada caso.
#[test]
fn vivo_execute_many_large_batches_errors_and_transactions() {
    let Some(db) = TestDb::new("lote_grande") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE T (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(32765) CHARACTER SET OCTETS)").unwrap();
    conn.execute_batch("CREATE TABLE S (TOTAL INTEGER)").unwrap();
    conn.execute_batch("CREATE PROCEDURE SOMA (N INTEGER) AS BEGIN INSERT INTO S VALUES (:N); END").unwrap();
    fn count(conn: &mut Connection, sql: &str) -> i64 {
        conn.prepare(sql).unwrap().query(()).unwrap().next().unwrap().get(0).unwrap()
    }
    let total = "SELECT COUNT(*) FROM T";
    let insert = "INSERT INTO T (ID, V) VALUES (?, ?)";

    // 32.784 bytes por linha no servidor: 1.000 linhas sao 3 execucoes e 32 mensagens
    let long = content(32_765);
    let rows = |from: i32, n: i32| {
        let long = &long[..];
        (from..from + n).map(move |id| (id, if id % 100 == 0 { long } else { &long[..5] }))
    };
    let mut stmt = conn.prepare(insert).unwrap();
    assert_eq!(stmt.execute_many(rows(0, 1000)).unwrap().affected, vec![Some(1); 1000]);
    assert_eq!(stmt.affected_rows(), Some(1000));
    // chave repetida na 2a execucao: nada das 1.000 fica
    let repeated = rows(5000, 1000).map(|(id, v)| (if id == 5700 { 3 } else { id }, v));
    let e = stmt.execute_many(repeated).unwrap_err();
    assert_eq!((e.phase, e.row, e.affected.len()), (BatchPhase::Execute, Some(700), 700), "{e}");
    assert_eq!((e.transaction, e.unknown), (BatchTransaction::RolledBack, None));
    // e o statement serve de novo, em lote e avulso
    assert_eq!(stmt.execute_many(rows(1000, 2)).unwrap().affected.len(), 2);
    stmt.query((1002, &b"x"[..])).unwrap();
    drop(stmt);
    assert_eq!(count(&mut conn, total), 1003);
    assert_eq!(count(&mut conn, "SELECT SUM(OCTET_LENGTH(V)) FROM T"), 11 * 32_765 + 991 * 5 + 1);

    // UPDATE com contagens diferentes e DELETE
    let mut stmt = conn.prepare("UPDATE T SET V = ? WHERE ID < ?").unwrap();
    assert_eq!(stmt.execute_many([("a", 0), ("b", 7), ("c", 20)]).unwrap().affected, [Some(0), Some(7), Some(20)]);
    drop(stmt);
    let mut stmt = conn.prepare("DELETE FROM T WHERE ID = ?").unwrap();
    assert_eq!(stmt.execute_many([(0,), (1,), (-1,)]).unwrap().affected, [Some(1), Some(1), Some(0)]);
    drop(stmt);
    conn.prepare("EXECUTE PROCEDURE SOMA(?)").unwrap().execute_many([(1,), (2,), (3,)]).unwrap();
    assert_eq!(count(&mut conn, "SELECT SUM(TOTAL) FROM S"), 6);

    // transacao de quem chamou: o erro nao a desfaz, o commit grava o que veio antes
    let mut trans = conn.transaction().unwrap();
    let mut stmt = trans.prepare(insert).unwrap();
    stmt.execute_many(rows(6000, 10)).unwrap();
    let e = stmt.execute_many([(7000, &b"a"[..]), (6001, b"b"), (7002, b"c")]).unwrap_err();
    assert_eq!((e.row, e.transaction), (Some(1), BatchTransaction::LeftToCaller));
    drop(stmt);
    trans.commit().unwrap();
    drop(trans);
    assert_eq!(count(&mut conn, "SELECT COUNT(*) FROM T WHERE ID >= 6000"), 11);

    // numero de parametros errado: o servidor recusa, nada fica gravado e a conexao segue boa
    let e = conn.prepare(insert).unwrap().execute_many([(1,), (2,)]).unwrap_err();
    assert_eq!(e.transaction, BatchTransaction::RolledBack, "{e:?}");
    // valor que o lote nao aceita (BLOB grande) vai linha a linha
    conn.execute_batch("CREATE TABLE G (ID INTEGER, B BLOB SUB_TYPE BINARY)").unwrap();
    let big = content(70_000);
    conn.prepare("INSERT INTO G VALUES (?, ?)").unwrap().execute_many([(1, &big[..]), (2, b"b")]).unwrap();
    assert_eq!(count(&mut conn, "SELECT SUM(OCTET_LENGTH(B)) FROM G"), 70_001);
    assert_eq!(count(&mut conn, total), 1012);
    assert!(!conn.is_broken());
}

/// Texto comprido como parametro avulso, em volta do limite de um VARCHAR.
#[test]
fn vivo_long_text_parameters_reach_a_blob_whole() {
    let Some(db) = TestDb::new("texto") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE T (ID INTEGER, B BLOB SUB_TYPE TEXT)").unwrap();
    for size in [32_764, 32_765, 32_766, 32_767, 32_768, 40_000, 65_535] {
        let text: String = (0..size).map(|i| char::from(b'a' + (i * 7 + i / 251) as u8 % 26)).collect();
        conn.execute("INSERT INTO T VALUES (?, ?)", (size, &text[..])).unwrap_or_else(|e| panic!("{size}: {e}"));
        let mut stmt = conn.prepare("SELECT B FROM T WHERE ID = ?").unwrap();
        let back: String = stmt.query((size,)).unwrap().next().unwrap().get(0).unwrap();
        assert!(back == text, "{size}: voltou {} bytes", back.len());
    }
}

/// BLOB com pedacos vazios no meio; BLOB que nao existe; transacao que nao existe. Depois de cada
/// erro a mesma conexao continua boa.
#[test]
fn vivo_odd_blobs_and_refused_requests_leave_the_connection_usable() {
    let Some(db) = TestDb::new("blobs_erros") else { return };
    let trans = |conn: &Connection| conn.default_trans().unwrap();
    for protocol in [OLDEST_PROTOCOL, NEWEST_PROTOCOL] {
        let mut conn = db.connect(&format!("max_protocol={protocol}"));
        let one = |conn: &mut Connection| -> i32 {
            conn.prepare("SELECT 1 FROM RDB$DATABASE").unwrap().query(()).unwrap().next().unwrap().get(0).unwrap()
        };
        let id = conn.test_write_segments(trans(&conn), &[b"a", b"", b"", b"bc", b""]).unwrap();
        assert_eq!(conn._get_blob_segments(&id, trans(&conn)).unwrap(), b"abc");
        conn.rollback().unwrap();

        let missing = conn._get_blob_segments(&vec![9; 8], trans(&conn));
        assert!(matches!(missing, Err(Error::FirebirdError(_))), "{missing:?}");
        assert_eq!(one(&mut conn), 1);

        let refused = conn.test_write_segments(9999, &[b"a"]);
        assert!(matches!(refused, Err(Error::FirebirdError(_))), "{refused:?}");
        assert_eq!(one(&mut conn), 1);
        assert!(!conn.is_broken());
    }
}

/// A celula lida e o valor gravado por [`row_of_every_type`]?
fn is_the_same(column: &str, cell: &CellValue, param: &Param) -> bool {
    match (cell, param) {
        (CellValue::Null, Param::Null) => true,
        (CellValue::Short(a), Param::Short(b)) => a == b,
        (CellValue::Long(a), Param::Long(b)) => a == b,
        (CellValue::Int64(a), Param::Long(b)) => *a == i64::from(*b),
        (CellValue::Int64(a), Param::Int64(b)) => a == b,
        (CellValue::Int128(a), Param::Int128(b)) => a == b,
        (CellValue::Float(a), Param::Float(b)) => a == b,
        (CellValue::Double(a), Param::Double(b)) => a == b,
        (CellValue::Date(a), Param::Date(b)) => a == b,
        (CellValue::Time(a), Param::Time(b)) => a == b,
        (CellValue::TimeStamp(a), Param::TimeStamp(b)) => a == b,
        (CellValue::TimeStampTz(a), Param::TimeStampTZ(b)) => a == b && a.timezone() == b.timezone(),
        (CellValue::Boolean(a), Param::Boolean(b)) => a == b,
        (CellValue::Decimal(a), Param::Decimal(b)) => a == b,
        // CHAR volta completado com espacos
        (CellValue::Text(a) | CellValue::Varying(a), Param::Text(b)) if column == "C" => a.trim_end() == b.trim_end(),
        (CellValue::Text(a) | CellValue::Varying(a), Param::Text(b)) => a == b,
        (CellValue::BlobText(a) | CellValue::BlobBinary(a), Param::Text(b)) => a == b.as_bytes(),
        (CellValue::BlobText(a) | CellValue::BlobBinary(a), Param::Blob(b)) => a == b,
        _ => false,
    }
}

/// Todo tipo de coluna volta igual ao que foi gravado, em cada protocolo, com e sem compressao e
/// cifra. O que foi negociado e o que o SERVIDOR diz da conexao, nao o que o driver acha.
#[test]
fn vivo_every_type_in_every_protocol_compression_and_cipher() {
    let Some(db) = TestDb::new("tipos") else { return };
    let mut conn = db.connect("");
    let columns: Vec<&str> = EVERY_TYPE.split(", ").filter_map(|c| c.trim_start().split(' ').next()).filter(|c| *c != "4)").collect();
    let rows: Vec<Vec<Param>> = (0..120).map(row_of_every_type).collect();
    conn.execute_batch(&format!("CREATE TABLE T ({EVERY_TYPE})")).unwrap();
    let insert = format!("INSERT INTO T ({}) VALUES ({})", columns.join(", "), vec!["?"; columns.len()].join(", "));
    conn.prepare(&insert).unwrap().execute_many(rows.iter().map(|r| &r[..])).unwrap();
    let config = "SELECT RDB$CONFIG_VALUE FROM RDB$CONFIG WHERE RDB$CONFIG_NAME = 'WireCrypt'";
    let wire_crypt: Option<String> = conn.prepare(config).unwrap().query(()).unwrap().next().unwrap().get(0).unwrap();
    let wire_crypt = wire_crypt.unwrap_or_else(|| "Required".into()); // NULL: o padrao de um servidor
    drop(conn);

    let sql = format!("SELECT {} FROM T ORDER BY ID", columns.join(", "));
    thread::scope(|scope| {
        for protocol in OLDEST_PROTOCOL..=NEWEST_PROTOCOL {
            for (compress, encrypt) in [(false, false), (false, true), (true, false), (true, true)] {
                let (db, rows, columns, sql, wire_crypt) = (&db, &rows, &columns, &sql, &wire_crypt);
                scope.spawn(move || {
                    let case = format!("max_protocol={protocol}&compress={compress}&wire_crypt={encrypt}");
                    let mut conn = match Connection::connect(&db.url(&case)) {
                        // Servidor que exige cifra e driver que nao a quer: recusado, nunca em claro.
                        Err(e) => return assert!(!encrypt && wire_crypt == "Required", "{case}, servidor {wire_crypt}: {e:?}"),
                        Ok(conn) => conn,
                    };
                    let negotiated = "SELECT MON$REMOTE_VERSION, MON$WIRE_COMPRESSED, MON$WIRE_ENCRYPTED, MON$WIRE_CRYPT_PLUGIN \
                                      FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = CURRENT_CONNECTION";
                    let (version, compressed, encrypted, cipher): (String, bool, bool, Option<String>) = conn
                        .prepare(negotiated)
                        .unwrap()
                        .query_map((), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap();
                    assert_eq!(version.trim_end(), format!("P{protocol}"), "{case}");
                    assert_eq!((compressed, encrypted), (compress, encrypt), "{case}");
                    // A semente das cifras ChaCha so vem do protocolo 16 em diante.
                    let expected = encrypt.then_some(if protocol >= 16 { "ChaCha64" } else { "Arc4" });
                    assert_eq!(cipher.as_deref().map(str::trim_end), expected, "{case}");

                    let mut stmt = conn.prepare(sql).unwrap();
                    let check = |id: usize, cells: &[CellValue]| {
                        for ((column, cell), param) in columns.iter().zip(cells).zip(&rows[id]) {
                            assert!(is_the_same(column, cell, param), "{case}, linha {id}, {column}: {cell:?} em vez de {param:?}");
                        }
                    };
                    let whole = stmt.query(()).unwrap();
                    assert_eq!(whole.enumerate().map(|(id, row)| check(id, row.cells())).count(), rows.len(), "{case}");
                    let mut id = 0;
                    let end = stmt.query_each((), |row| {
                        check(id, row.cells());
                        id += 1;
                        Ok(Continue(()))
                    });
                    assert_eq!(end.unwrap().rows, rows.len(), "{case}");
                });
            }
        }
    });
}

/// Linhas travadas por outra conexao sao puladas, uma so vez cada; e erro no 2o lote seguido de nova
/// execucao do mesmo statement, dentro da transacao de quem chamou.
#[test]
fn vivo_locks_and_errors_inside_a_transaction() {
    let Some(db) = TestDb::new("travas") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE T (N INTEGER NOT NULL PRIMARY KEY)").unwrap();
    conn.prepare("INSERT INTO T VALUES (?)").unwrap().execute_many((1..=2500).map(|n| (n,))).unwrap();

    let mut trans = conn.transaction().unwrap();
    let locked = trans.prepare("SELECT N FROM T WHERE N <= 1205 AND N > 1195 WITH LOCK").unwrap().query(()).unwrap().count();
    assert_eq!(locked, 10);
    let expected: Vec<i32> = (1..=2500).filter(|n| !(1196..=1205).contains(n)).collect();
    for size in [400, 1000] {
        let mut other = db.connect(&format!("fetch_size={size}"));
        let mut other = other.transaction().unwrap();
        let mut stmt = other.prepare("SELECT N FROM T ORDER BY N WITH LOCK SKIP LOCKED").unwrap();
        let whole: Vec<i32> = stmt.query_map((), |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert!(whole == expected, "lote {size}: {} linhas", whole.len());
        let mut each = Vec::new();
        stmt.query_each((), |r| {
            each.push(r.get::<i32>(0)?);
            Ok(Continue(()))
        })
        .unwrap();
        assert!(each == expected, "lote {size}, uma a uma: {} linhas", each.len());
        drop(stmt);
        other.rollback().unwrap();
    }
    trans.rollback().unwrap();
    drop(trans);

    for isolation_level in [IsolationLevel::ReadCommitted, IsolationLevel::ReadConsistency, IsolationLevel::Snapshot] {
        let options = TransactionOptions { isolation_level, ..Default::default() };
        let mut trans = conn.transaction_with_options(options).unwrap();
        let mut stmt = trans.prepare("SELECT N, 1 / (CAST(? AS INTEGER) - N) FROM T").unwrap();
        for _ in 0..2 {
            assert!(matches!(stmt.query((700,)), Err(Error::FirebirdError(_))));
            assert_eq!(stmt.query((5000,)).unwrap().count(), 2500);
        }
        drop(stmt);
        trans.commit().unwrap();
    }

    // Linha recusada no meio do lote: nada fica. Na conversao o servidor recusa o lote inteiro, sem
    // dizer a linha (`DsqlBatch::execute`, `mapInOut` fora do `try`).
    for (rows, refused) in [(["9001", "1", "9003"], Some(1)), (["9001", "x", "9003"], None)] {
        let e = conn.prepare("INSERT INTO T VALUES (?)").unwrap().execute_many(rows.map(|n| (n,))).unwrap_err();
        assert_eq!((e.row, e.transaction), (refused, BatchTransaction::RolledBack), "{e:?}");
        assert!(!conn.is_broken());
    }
    let left: i64 = conn.prepare("SELECT COUNT(*) FROM T").unwrap().query(()).unwrap().next().unwrap().get(0).unwrap();
    assert_eq!(left, 2500);
}

/// O servidor avalia o lote pedido e mais um. Quem trava registro ou avanca sequencia ao ler pede no
/// maximo 400, com qualquer `fetch_size`: lida 1 linha de 1.500, 800 travadas e a sequencia em 800.
#[test]
fn vivo_a_partly_read_result_locks_and_counts_at_most_800() {
    let Some(db) = TestDb::new("adiante") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE T (N INTEGER NOT NULL PRIMARY KEY)").unwrap();
    conn.execute_batch("CREATE SEQUENCE S").unwrap();
    conn.prepare("INSERT INTO T VALUES (?)").unwrap().execute_many((1..=1500).map(|n| (n,))).unwrap();
    for options in ["", "fetch_size=1000"] {
        let mut reader = db.connect(options);
        let mut trans = reader.transaction().unwrap();
        let sequence = "SELECT GEN_ID(S, 0) FROM RDB$DATABASE";
        let free = "SELECT N FROM T WITH LOCK SKIP LOCKED";
        for (sql, expected) in [("SELECT N FROM T WITH LOCK", (800, 0)), ("SELECT GEN_ID(S, 1) FROM T", (0, 800))] {
            let before: i64 = conn.prepare(sequence).unwrap().query(()).unwrap().next().unwrap().get(0).unwrap();
            let mut seen = (0, 0);
            let end = trans.prepare(sql).unwrap().query_each((), |_| {
                thread::sleep(Duration::from_millis(200)); // o servidor adianta o lote seguinte
                let mut look = conn.transaction().unwrap();
                let unlocked = look.prepare(free).unwrap().query(()).unwrap().count();
                look.rollback().unwrap();
                drop(look);
                let now: i64 = conn.prepare(sequence).unwrap().query(()).unwrap().next().unwrap().get(0).unwrap();
                seen = (1500 - unlocked, now - before);
                Ok(Break(()))
            });
            assert_eq!(end.unwrap().rows, 1);
            assert_eq!(seen, expected, "{sql} com {options:?}");
            trans.rollback().unwrap();
            drop(trans);
            trans = reader.transaction().unwrap();
        }
    }
}

/// Linha com `delay` em cada sentido. No servidor da propria maquina as operacoes terminam antes de
/// dar tempo de larga-las no meio.
pub(crate) fn slow_line(delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(server) = TcpStream::connect(test_host()) else { continue };
            let _ = (client.set_nodelay(true), server.set_nodelay(true));
            let back = (server.try_clone().unwrap(), client.try_clone().unwrap());
            for (mut from, mut to) in [(client, server), back] {
                thread::spawn(move || {
                    let mut buffer = vec![0; 1 << 16];
                    while let Ok(n @ 1..) = from.read(&mut buffer) {
                        thread::sleep(delay);
                        if to.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = (from.shutdown(Shutdown::Both), to.shutdown(Shutdown::Both));
                });
            }
        }
    });
    address
}

/// Intermediario que derruba a conexao depois de um numero escolhido de bytes de pedido.
struct Cutter {
    address: String,
    /// Bytes de pedido que ainda passam. Com o ultimo, as respostas param de voltar.
    left: Arc<AtomicI64>,
    /// `left` a cada resposta devolvida: onde termina cada pedido.
    answered: Arc<Mutex<Vec<i64>>>,
}

impl Cutter {
    fn new() -> Cutter {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (left, answered) = (Arc::new(AtomicI64::new(i64::MAX)), Arc::new(Mutex::new(Vec::new())));
        let (budget, answers) = (left.clone(), answered.clone());
        thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut server = TcpStream::connect(test_host()).unwrap();
            let _ = (client.set_nodelay(true), server.set_nodelay(true));
            let (mut from, mut back) = (server.try_clone().unwrap(), client.try_clone().unwrap());
            let muted = budget.clone();
            thread::spawn(move || {
                let mut buffer = vec![0; 1 << 16];
                while let Ok(n @ 1..) = from.read(&mut buffer) {
                    let left = muted.load(Ordering::SeqCst);
                    if left > 0 {
                        answers.lock().unwrap().push(left);
                        if back.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                }
                let _ = back.shutdown(Shutdown::Both);
            });
            let mut buffer = vec![0; 1 << 20];
            while let Ok(n @ 1..) = client.read(&mut buffer) {
                let left = budget.fetch_sub(n as i64, Ordering::SeqCst);
                let pass = n.min(left.max(0) as usize);
                if server.write_all(&buffer[..pass]).is_err() {
                    break;
                }
                if left <= n as i64 {
                    thread::sleep(Duration::from_millis(60)); // tempo de o servidor atender
                    break;
                }
            }
            let _ = (server.shutdown(Shutdown::Both), client.shutdown(Shutdown::Both));
        });
        Cutter { address, left, answered }
    }
}

/// Conexao derrubada no meio de cada pedido de um `execute_many`, no ultimo byte dele e logo depois
/// dele, antes da resposta: ou grava tudo ou nada, e o driver nunca afirma o que nao sabe.
#[test]
fn vivo_a_batch_cut_at_every_request_is_all_or_nothing() {
    const ROWS: i32 = 3000;
    let Some(db) = TestDb::new("queda") else { return };
    let mut conn = db.connect("");
    conn.execute_batch("CREATE TABLE T (CASO INTEGER, N INTEGER, V VARCHAR(200))").unwrap();
    let mut case = 0;
    // Grava um lote com `allowed` bytes de pedido; devolve o resultado e onde terminou cada pedido.
    let mut batch = |allowed: i64| {
        case += 1;
        let cutter = Cutter::new();
        let mut cut = Connection::connect(&db.url_through(&cutter.address, "socket_timeout=10")).unwrap();
        let mut stmt = cut.prepare("INSERT INTO T VALUES (?, ?, ?)").unwrap();
        cutter.answered.lock().unwrap().clear();
        cutter.left.store(allowed, Ordering::SeqCst);
        let text = "v".repeat(200);
        let result = stmt.execute_many((0..ROWS).map(|n| (case, n, &text[..])));
        let mut ends: Vec<i64> = cutter.answered.lock().unwrap().iter().map(|left| allowed - left).collect();
        ends.dedup();
        cutter.left.store(0, Ordering::SeqCst);
        drop(stmt);
        let broken = cut.is_broken();
        drop(cut);
        thread::sleep(Duration::from_millis(60));
        let sql = "SELECT COUNT(*) FROM T WHERE CASO = ?";
        let saved: i64 = conn.prepare(sql).unwrap().query((case,)).unwrap().next().unwrap().get(0).unwrap();
        assert!(saved == 0 || saved == i64::from(ROWS), "{allowed} bytes: {saved} linhas");
        (result.map(|_| ()), broken, saved != 0, ends)
    };
    let (whole, broken, saved, ends) = batch(i64::MAX);
    whole.unwrap();
    assert!(!broken && saved && ends.len() >= 3, "abrir, executar e confirmar: {ends:?}");

    let mut outcomes = Vec::new();
    let mut previous = 0;
    for end in ends {
        for allowed in [(previous + end) / 2, end - 1, end] {
            let (result, broken, saved, _) = batch(allowed);
            let Err(e) = result else {
                assert!(saved, "{allowed} bytes: confirmou o que nao gravou");
                continue;
            };
            assert!(broken, "{allowed} bytes: {e:?}");
            assert_eq!(e.transaction, BatchTransaction::Unknown, "{allowed} bytes: {e:?}");
            outcomes.push((allowed, e.phase, saved));
        }
        previous = end;
    }
    eprintln!("queda: {outcomes:?}");
    for phase in [BatchPhase::Execute, BatchPhase::Finish] {
        assert!(outcomes.iter().any(|(_, p, saved)| *p == phase && !saved), "nada foi cortado em {phase:?}: {outcomes:?}");
    }
    // Gravado sem o driver saber: so quando o commit chegou e a resposta se perdeu.
    let unknown: Vec<_> = outcomes.iter().filter(|(_, _, saved)| *saved).collect();
    assert!(matches!(unknown[..], [(_, BatchPhase::Finish, _)]), "{outcomes:?}");
}
