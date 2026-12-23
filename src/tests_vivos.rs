//! Testes contra um servidor Firebird de verdade, num banco criado e apagado por cada teste.
//!
//! So rodam com `FIREBIRD_TEST_HOST=servidor:porta`; `FIREBIRD_TEST_DIR` e a pasta do banco NO
//! servidor (padrao `/tmp`), `ISC_USER` e `ISC_PASSWORD` sao o usuario e a senha.

use crate::wireprotocol::{NEWEST_PROTOCOL, OLDEST_PROTOCOL};
use crate::{Connection, Error, PFLAG_COMPRESS};
use std::env;
use std::ops::ControlFlow::{Break, Continue};
use std::thread;

pub(crate) struct TestDb {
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
        Some(TestDb { url })
    }

    pub(crate) fn connect(&self, options: &str) -> Connection {
        Connection::connect(&format!("{}?{options}", self.url)).expect("conectar no banco de teste")
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let mut conn = self.connect("");
        // Conexao que o teste deixou aberta impediria a remocao.
        let others = "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID <> CURRENT_CONNECTION AND MON$SYSTEM_FLAG = 0";
        let _ = conn.execute(others, ());
        if let Err(e) = conn.test_drop_database() {
            eprintln!("O BANCO DE TESTE FICOU NO SERVIDOR: {e:?}");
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

        // Divisao por zero na linha 700: com lote de 400 cai no 2o; as linhas anteriores chegam.
        if size == 400 {
            let mut stmt = conn.prepare("SELECT N, 1 / (700 - N) FROM NUMEROS").unwrap();
            for _ in 0..2 {
                let mut seen = 0;
                let result = stmt.query_each((), |r| {
                    seen = r.get(0)?;
                    Ok(Continue(()))
                });
                assert!(matches!(result, Err(Error::FirebirdError(_))), "{result:?}");
                assert_eq!(seen, 699);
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
