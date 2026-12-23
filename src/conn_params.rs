// MIT License
//
// Copyright (c) 2021 Hajime Nakagami<nakagami@gmail.com>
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

use std::collections::HashMap;

use super::error::UrlError;
use super::wireprotocol::{DEFAULT_FETCH_SIZE, NEWEST_PROTOCOL, OLDEST_PROTOCOL};
use percent_encoding::percent_decode;
use url::Url;

#[derive(Debug)]
pub struct ConnParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub db_name: String,
}

impl ConnParams {
    pub fn from_url(s: &str) -> Result<(ConnParams, HashMap<String, String>), UrlError> {
        let url = Url::parse(s)?;
        if url.scheme() != "firebird" {
            return Err(UrlError::UnsupportedScheme(url.scheme().to_string()));
        }
        if url.cannot_be_a_base() {
            return Err(UrlError::BadUrl);
        }

        // URL sem host ("firebird:///db") e erro de URL, nao panic.
        let host = url.host().ok_or(UrlError::BadUrl)?.to_string();
        let port = url.port().unwrap_or(3050);
        let username = percent_decode(url.username().as_ref())
            .decode_utf8_lossy()
            .into_owned();
        // "user:@host" (senha vazia) vem como None no crate url: senha vazia, nao panic.
        let password = percent_decode(url.password().unwrap_or("").as_ref())
            .decode_utf8_lossy()
            .into_owned();
        let mut db_name = percent_decode(url.path().as_ref())
            .decode_utf8_lossy()
            .into_owned();
        let mut slash_count = 0;
        for b in db_name.as_bytes() {
            if b == &b'/' {
                slash_count += 1;
            }
        }
        if slash_count == 1 {
            // "/foo.fdb" -> "foo.fdb"
            db_name = db_name[1..].to_string();
        } else if db_name.len() > 3 && db_name.as_bytes()[0] == b'/' && db_name.as_bytes()[2] == b':' {
            // Windows path fix: "/C:/path/file.fdb" -> "C:/path/file.fdb"
            db_name = db_name[1..].to_string();
        }

        let mut options: HashMap<String, String> = url.query_pairs().into_owned().collect();
        options
            .entry(String::from("role"))
            .or_insert("".to_string());
        options
            .entry(String::from("timezone"))
            .or_insert("".to_string());
        options
            .entry(String::from("wire_crypt"))
            .or_insert("true".to_string());
        options
            .entry(String::from("auth_plugin_name"))
            .or_insert("Srp256".to_string());
        options
            .entry(String::from("page_size"))
            .or_insert("4096".to_string());
        options
            .entry(String::from("compress"))
            .or_insert("false".to_string());
        let fetch_size = options
            .entry(String::from("fetch_size"))
            .or_insert(DEFAULT_FETCH_SIZE.to_string());
        if !fetch_size.parse::<u32>().is_ok_and(|n| (1..=1000).contains(&n)) {
            return Err(UrlError::InvalidValue("fetch_size".to_string(), fetch_size.clone()));
        }
        if let Some(v) = options.get("max_protocol")
            && !v.parse::<u32>().is_ok_and(|n| (OLDEST_PROTOCOL..=NEWEST_PROTOCOL).contains(&n))
        {
            return Err(UrlError::InvalidValue("max_protocol".to_string(), v.clone()));
        }
        // page_size so vale como u32: erro de URL aqui, nao panic na hora de criar o banco.
        if let Some(v) = options.get("page_size") {
            if v.parse::<u32>().is_err() {
                return Err(UrlError::InvalidValue("page_size".to_string(), v.clone()));
            }
        }
        Ok((
            ConnParams {
                host,
                port,
                username,
                password,
                db_name,
            },
            options,
        ))
    }
}

#[test]
fn test_conn_params() {
    let (params, _options) =
        ConnParams::from_url("firebird://user:pass%20word@localhost:3051/foo/bar.fdb").unwrap();
    assert_eq!(&params.host, "localhost");
    assert_eq!(params.port, 3051u16);
    assert_eq!(&params.username, "user");
    assert_eq!(&params.password, "pass word");
    assert_eq!(&params.db_name, "/foo/bar.fdb");

    let (params, _options) = ConnParams::from_url("firebird://user:pass@foo/bar.fdb").unwrap();

    assert_eq!(&params.host, "foo");
    assert_eq!(params.port, 3050u16);
    assert_eq!(&params.username, "user");
    assert_eq!(&params.password, "pass");
    assert_eq!(&params.db_name, "bar.fdb"); // leading slash omited

    let (_params, options) =
        ConnParams::from_url("firebird://user:pass@localhost/foo/bar.fdb?page_size=1234").unwrap();
    assert_eq!(&options["page_size"], "1234");
}

#[test]
fn url_without_host_empty_password_or_bad_page_size_never_panics() {
    // sem host: erro
    assert!(matches!(
        ConnParams::from_url("firebird:///db.fdb"),
        Err(UrlError::BadUrl)
    ));
    // senha vazia (gerada por fb-pump com DB_PASS vazio): valida, senha ""
    let (params, _) = ConnParams::from_url("firebird://SYSDBA:@host:3050/db.fdb").unwrap();
    assert_eq!(&params.password, "");
    assert_eq!(&params.username, "SYSDBA");
    // sem senha nenhuma tambem
    let (params, _) = ConnParams::from_url("firebird://SYSDBA@host/db.fdb").unwrap();
    assert_eq!(&params.password, "");
    // page_size que nao e u32
    for bad in ["abc", "-1", "99999999999", ""] {
        let url = format!("firebird://u:p@host/db.fdb?page_size={bad}");
        assert!(
            matches!(ConnParams::from_url(&url), Err(UrlError::InvalidValue(_, _))),
            "{bad}"
        );
    }
}

#[test]
fn max_protocol_goes_from_13_to_19() {
    let parse = |value: &str| ConnParams::from_url(&format!("firebird://u:p@localhost/db?max_protocol={value}"));
    for good in ["13", "17", "19"] {
        assert_eq!(parse(good).unwrap().1["max_protocol"], good);
    }
    for bad in ["12", "20", "", "x"] {
        assert!(matches!(parse(bad), Err(UrlError::InvalidValue(name, _)) if name == "max_protocol"), "{bad}");
    }
}

#[test]
fn fetch_size_goes_from_1_to_1000_and_defaults_to_1000() {
    let fetch_size = |value: &str| {
        ConnParams::from_url(&format!("firebird://u:p@localhost/db?fetch_size={value}")).map(|(_, o)| o["fetch_size"].clone())
    };
    for good in ["1", "400", "1000"] {
        assert_eq!(fetch_size(good).unwrap(), good);
    }
    for bad in ["0", "1001", "-1", "", "muitas"] {
        assert!(matches!(fetch_size(bad), Err(UrlError::InvalidValue(name, _)) if name == "fetch_size"), "{bad}");
    }
    let (_, options) = ConnParams::from_url("firebird://u:p@localhost/db").unwrap();
    assert_eq!(options["fetch_size"], "1000");
}
