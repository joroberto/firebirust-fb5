//! Testes contra um servidor Firebird de verdade, num banco criado e apagado por cada teste.
//!
//! So rodam com `FIREBIRD_TEST_HOST=servidor:porta`; `FIREBIRD_TEST_DIR` e a pasta do banco NO
//! servidor (padrao `/tmp`), `ISC_USER` e `ISC_PASSWORD` sao o usuario e a senha.

use crate::wireprotocol::{NEWEST_PROTOCOL, OLDEST_PROTOCOL};
use crate::{Connection, Error, PFLAG_COMPRESS};
use std::env;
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
    let sizes = [0, 1, 8190, 31_999, 32_000, 32_001, 65_530, 65_531, 65_532, 65_533, 65_535, 65_536, 256_000, 256_001, 1_000_000];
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
