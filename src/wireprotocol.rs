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

#![allow(dead_code)]

use hex;
use num_bigint::BigInt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::prelude::*;

use super::cellvalue::CellValue;
use super::conn_params::ConnParams;
use super::error::{Error, FirebirdError};
use super::wirechannel::WireChannel;
use super::xsqlvar::XSQLVar;
use super::*;

const PLUGIN_NAME_LIST: &str = "Srp256,Srp";
pub(crate) const BUFFER_LEN: u32 = 8192;
const MAX_CHAR_LENGTH: usize = 32767;
const BLOB_SEGMENT_SIZE: usize = 32000;
/// Gravacao de BLOB: bytes por envio.
const BLOB_WRITE_GROUP: usize = 8 * BLOB_SEGMENT_SIZE;
/// Leitura de BLOB: bytes por pedido e pedidos por envio.
const BLOB_READ_SIZE: u32 = 65535;
const BLOB_READ_GROUP: usize = 4;
/// Maior BLOB que vem junto da linha (o limite do servidor).
const MAX_INLINE_BLOB: usize = 65535;
/// "O ultimo objeto criado" (`INVALID_OBJECT` do servidor). So com respostas adiadas, so para ler.
const LAST_OBJECT: i32 = -1;

pub(crate) const OLDEST_PROTOCOL: u32 = 13;
pub(crate) const NEWEST_PROTOCOL: u32 = 19;

/// Buffer de saida que cresceu alem disto por causa de um valor grande devolve a memoria.
const WRITE_BUFFER_KEEP: usize = 256 * 1024;

/// Linhas por pedido quando a URL nao diz outra coisa.
pub(crate) const DEFAULT_FETCH_SIZE: u32 = 1000;

/// Teto de linhas por pedido do SQL que muda alguma coisa ao ser lido (`has_effect_when_read`).
pub(crate) const MAX_ROWS_WITH_EFFECT: u32 = 400;

macro_rules! debug_print {
    //    ($( $args:expr ),*) => { println!( $( $args ),* ); }
    ($( $args:expr ),*) => {};
}

fn info_sql_select_describe_vars() -> [u8; 13] {
    [
        ISC_INFO_SQL_SELECT,
        ISC_INFO_SQL_DESCRIBE_VARS,
        ISC_INFO_SQL_SQLDA_SEQ,
        ISC_INFO_SQL_TYPE,
        ISC_INFO_SQL_SUB_TYPE,
        ISC_INFO_SQL_SCALE,
        ISC_INFO_SQL_LENGTH,
        ISC_INFO_SQL_NULL_IND,
        ISC_INFO_SQL_FIELD,
        ISC_INFO_SQL_RELATION,
        ISC_INFO_SQL_OWNER,
        ISC_INFO_SQL_ALIAS,
        ISC_INFO_SQL_DESCRIBE_END,
    ]
}

/// Versoes do protocolo oferecidas ao servidor, da mais antiga a mais nova; ele fica com a de maior
/// peso que conhece. `?max_protocol=` corta a lista.
fn protocol_list(options: &HashMap<String, String>) -> Vec<Vec<u8>> {
    let compress = options.get("compress").is_some_and(|v| v == "true" || v == "1");
    let max_type = if compress { PTYPE_LAZY_SEND | PFLAG_COMPRESS } else { PTYPE_LAZY_SEND };
    // Ja validado em `ConnParams::from_url`.
    let newest = options.get("max_protocol").and_then(|v| v.parse().ok()).unwrap_or(NEWEST_PROTOCOL);
    (OLDEST_PROTOCOL..=newest)
        .map(|version| {
            // versao, arquitetura generica, tipo minimo e maximo, peso
            let entry = [0xffff_8000 | version, 1, 0, max_type, (version - 9) * 2];
            entry.iter().flat_map(|n| n.to_be_bytes()).collect()
        })
        .collect()
}

pub struct WireProtocol {
    write_buf: Vec<u8>,
    /// Linhas por pedido (`?fetch_size=`).
    pub(crate) fetch_size: u32,

    channel: WireChannel,
    host: String,
    port: u16,

    pub(crate) db_handle: i32,

    pub(crate) protocol_version: i32,
    accept_architecture: i32,
    pub(crate) accept_type: u32,
    pub(crate) lazy_response_count: i32,

    accept_plugin_name: String,
    auth_data: Option<Vec<u8>>,

    // Time Zone
    timezone: String,

    inline_blobs: InlineBlobs,
    /// O ultimo erro foi "transacao desconhecida".
    pub(crate) unknown_transaction: bool,
}

/// Leitor com limites do buffer de info do describe: falta de byte e `None`, nunca panic.
struct InfoReader<'a> {
    buf: &'a [u8],
    i: usize,
}

impl<'a> InfoReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, i: 0 }
    }
    fn peek(&self) -> Option<u8> {
        self.buf.get(self.i).copied()
    }
    fn peek2(&self) -> Option<u8> {
        self.buf.get(self.i + 1).copied()
    }
    fn u8(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.i += 1;
        Some(b)
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.i.checked_add(n)?;
        let s = self.buf.get(self.i..end)?;
        self.i = end;
        Some(s)
    }
    /// Item do info: tamanho u16 little endian e o valor.
    fn item(&mut self) -> Option<&'a [u8]> {
        let l = self.take(2)?;
        let n = u16::from_le_bytes([l[0], l[1]]) as usize;
        self.take(n)
    }
    fn rest(&self) -> &'a [u8] {
        &self.buf[self.i.min(self.buf.len())..]
    }
}

/// Inteiro little endian de 1 a 4 bytes.
fn info_uint(v: &[u8]) -> Option<u32> {
    if v.is_empty() || v.len() > 4 {
        return None;
    }
    Some(v.iter().rev().fold(0u32, |acc, b| (acc << 8) | *b as u32))
}

const MAX_COLUMNS: usize = 32767;
const MAXIMO_SQLLEN: i32 = 65535;
const MALFORMED: &str = "describe do statement malformado";

/// Itens de coluna do describe (`isc_info_sql_*`). `Ok(proximo indice)` quando o servidor
/// truncou e pede continuacao; `Ok(-1)` quando acabou. Tudo checado: buffer curto, tag
/// desconhecida e indice fora de 1..=colunas sao erro.
fn parse_select_items_buf(buf: &[u8], xsqlda: &mut [XSQLVar]) -> Result<isize, &'static str> {
    let mut r = InfoReader::new(buf);
    let mut index: usize = 0;
    loop {
        let item = r.u8().ok_or(MALFORMED)?;
        if item == ISC_INFO_END {
            break;
        }
        match item {
            ISC_INFO_SQL_SQLDA_SEQ => {
                index = info_uint(r.item().ok_or(MALFORMED)?).ok_or(MALFORMED)? as usize;
            }
            ISC_INFO_SQL_TYPE
            | ISC_INFO_SQL_SUB_TYPE
            | ISC_INFO_SQL_SCALE
            | ISC_INFO_SQL_LENGTH
            | ISC_INFO_SQL_NULL_IND => {
                let value = info_uint(r.item().ok_or(MALFORMED)?).ok_or(MALFORMED)?;
                if index == 0 || index > xsqlda.len() {
                    return Err(MALFORMED);
                }
                let x = &mut xsqlda[index - 1];
                match item {
                    ISC_INFO_SQL_TYPE => x.sqltype = if value % 2 != 0 { value - 1 } else { value },
                    ISC_INFO_SQL_SUB_TYPE => x.sqlsubtype = value as i32,
                    ISC_INFO_SQL_SCALE => x.sqlscale = value as i32,
                    ISC_INFO_SQL_LENGTH => x.sqllen = value as i32,
                    _ => x.null_ok = value != 0,
                }
            }
            ISC_INFO_SQL_FIELD | ISC_INFO_SQL_RELATION | ISC_INFO_SQL_OWNER | ISC_INFO_SQL_ALIAS => {
                let text = utils::bytes_to_str(r.item().ok_or(MALFORMED)?);
                if index == 0 || index > xsqlda.len() {
                    return Err(MALFORMED);
                }
                let x = &mut xsqlda[index - 1];
                match item {
                    ISC_INFO_SQL_FIELD => x.fieldname = text,
                    ISC_INFO_SQL_RELATION => x.relname = text,
                    ISC_INFO_SQL_OWNER => x.ownname = text,
                    _ => x.aliasname = text,
                }
            }
            ISC_INFO_TRUNCATED => return Ok(index as isize),
            ISC_INFO_SQL_DESCRIBE_END => {}
            _ => return Err(MALFORMED),
        }
    }
    Ok(-1)
}

/// `[select, describe_vars, tamanho, n colunas]` seguido dos itens: o cabecalho do describe.
/// Devolve o numero de colunas e os itens que vem depois.
fn describe_head<'a>(r: &mut InfoReader<'a>) -> Result<usize, &'static str> {
    if r.u8() != Some(ISC_INFO_SQL_SELECT) || r.u8() != Some(ISC_INFO_SQL_DESCRIBE_VARS) {
        return Err(MALFORMED);
    }
    let columns = info_uint(r.item().ok_or(MALFORMED)?).ok_or(MALFORMED)? as usize;
    if columns > MAX_COLUMNS {
        return Err(MALFORMED);
    }
    Ok(columns)
}

/// Primeiro buffer do prepare: tipo do statement e, se houver, o describe das colunas.
/// Devolve (tipo, colunas ainda sem validar, proximo indice a pedir ou -1).
fn parse_describe_first(buf: &[u8]) -> Result<(u32, Vec<XSQLVar>, isize), &'static str> {
    let mut r = InfoReader::new(buf);
    let mut stmt_type = 0;
    let mut xsqlda: Vec<XSQLVar> = Vec::new();
    let mut next = -1isize;
    while let Some(tag) = r.peek() {
        if tag == ISC_INFO_SQL_STMT_TYPE {
            r.u8();
            stmt_type = info_uint(r.item().ok_or(MALFORMED)?).ok_or(MALFORMED)?;
        } else if tag == ISC_INFO_SQL_SELECT && r.peek2() == Some(ISC_INFO_SQL_DESCRIBE_VARS) {
            let columns = describe_head(&mut r)?;
            xsqlda = (0..columns).map(|_| XSQLVar::new()).collect();
            next = parse_select_items_buf(r.rest(), &mut xsqlda)?;
            break;
        } else {
            break;
        }
    }
    Ok((stmt_type, xsqlda, next))
}

/// Continuacao do describe (mesma forma do cabecalho, sem tipo de statement).
fn parse_describe_more(buf: &[u8], xsqlda: &mut [XSQLVar]) -> Result<isize, &'static str> {
    let mut r = InfoReader::new(buf);
    let columns = describe_head(&mut r)?;
    if columns != xsqlda.len() {
        return Err(MALFORMED);
    }
    parse_select_items_buf(r.rest(), xsqlda)
}

/// Tipos que o driver sabe ler/escrever e tamanhos coerentes; o resto e erro no prepare.
fn validate_columns(xsqlda: &[XSQLVar]) -> Result<(), &'static str> {
    for x in xsqlda {
        if !x.is_supported_type() || x.sqllen < 0 || x.sqllen > MAXIMO_SQLLEN {
            return Err("coluna com tipo ou tamanho invalido no describe");
        }
    }
    Ok(())
}

#[derive(Default, Debug, PartialEq, Eq)]
struct RecordCounts {
    select: u32,
    insert: u32,
    update: u32,
    delete: u32,
    has_insert: bool,
    has_update: bool,
    has_delete: bool,
}

impl RecordCounts {
    /// Contador do tipo do statement (INSERT/UPDATE/DELETE); `None` se o servidor NAO mandou esse
    /// contador (um buffer so com o de SELECT, por exemplo, nao vale para um DML) ou se o tipo
    /// nao e DML.
    fn for_statement(&self, stmt_type: u32) -> Option<u32> {
        match stmt_type {
            ISC_INFO_SQL_STMT_INSERT => self.has_insert.then_some(self.insert),
            ISC_INFO_SQL_STMT_UPDATE => self.has_update.then_some(self.update),
            ISC_INFO_SQL_STMT_DELETE => self.has_delete.then_some(self.delete),
            _ => None,
        }
    }

    fn dml(&self) -> u32 {
        self.insert.saturating_add(self.update).saturating_add(self.delete)
    }
}

/// Resposta de `isc_info_sql_records`: `[23, u16, (item, u16, u32)..., 1]`. Os itens vem em
/// qualquer ordem (o Firebird manda update, delete, select, insert), identificados pelo id;
/// buffer curto, id/valor invalido ou sem nenhum item conhecido e `None`.
fn parse_records(buf: &[u8]) -> Option<RecordCounts> {
    let mut r = InfoReader::new(buf);
    if r.u8()? != ISC_INFO_SQL_RECORDS {
        return None;
    }
    let body = r.item()?;
    let mut items = InfoReader::new(body);
    let mut counts = RecordCounts::default();
    let mut known = false;
    while let Some(id) = items.u8() {
        if id == ISC_INFO_END {
            break;
        }
        let value = info_uint(items.item()?)?;
        match id as u32 {
            ISC_INFO_REQ_SELECT_COUNT => counts.select = value,
            ISC_INFO_REQ_INSERT_COUNT => {
                counts.insert = value;
                counts.has_insert = true;
            }
            ISC_INFO_REQ_UPDATE_COUNT => {
                counts.update = value;
                counts.has_update = true;
            }
            ISC_INFO_REQ_DELETE_COUNT => {
                counts.delete = value;
                counts.has_delete = true;
            }
            _ => continue,
        }
        known = true;
    }
    known.then_some(counts)
}

/// Campo da chave publica B do servidor: `[u16 tamanho][hexa]`. O tamanho anunciado tem de bater
/// com o que veio, caber no grupo (<= 256 digitos),
/// ser so digitos hexadecimais (sem sinal) e 0 < B < N.
fn parse_server_public(field: &[u8]) -> Option<BigInt> {
    let head = field.get(..2)?;
    let announced = u16::from_le_bytes([head[0], head[1]]) as usize;
    let digits = &field[2..];
    if announced == 0 || announced != digits.len() || announced > 256 {
        return None;
    }
    if !digits.iter().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    utils::try_big_int_from_hex_string(digits).filter(srp::valid_server_public)
}

/// Tetos de comprimento lidos do fio (recusados antes de ler).
const MAX_TEXT: usize = 65536;
const MAX_RESPONSE_BUF: usize = 16 * 1024 * 1024;
const MAX_HANDSHAKE_FIELD: usize = 65536;
const MAX_BLOB_BYTES: usize = 1 << 30;
/// Respostas seguidas sem nenhum byte e sem fim, na leitura de BLOB.
const MAX_EMPTY_ANSWERS: usize = 16;

/// Prazo de leitura/escrita das operacoes de limpeza (detach, rollback, free) numa conexao
/// que ainda parece saudavel.
const CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Sem prazo de socket configurado: quanto esperar pelo resto de respostas depois de um erro e por
/// um envio que pode encontrar o servidor ocupado respondendo.
#[cfg(not(test))]
const LEFTOVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const LEFTOVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Poe em `message` o texto de um erro com `@1` a `@9` trocados pelos argumentos, como o servidor
/// faz: numa passada so, sem reler o que ja foi encaixado. Argumento que nao veio deixa a marca.
fn fill_message(template: &str, args: &[String], message: &mut String) {
    // Em `errmsgs` o fim de linha esta escrito como `\` e `n`.
    let line = template.strip_suffix("\\n");
    let mut parts = line.unwrap_or(template).split('@');
    message.push_str(parts.next().unwrap_or_default());
    for part in parts {
        let number = part.chars().next().and_then(|c| c.to_digit(10)).unwrap_or(0) as usize;
        match number.checked_sub(1).and_then(|n| args.get(n)) {
            Some(arg) => {
                message.push_str(arg);
                message.push_str(&part[1..]);
            }
            None => {
                message.push('@');
                message.push_str(part);
            }
        }
    }
    if line.is_some() {
        message.push('\n');
    }
}

/// Junta os pedacos `[tamanho: 2 bytes LE][dados]` em `blob`; `false` = nao fecham exatos.
fn append_segments(mut raw: &[u8], blob: &mut Vec<u8>) -> bool {
    while let Some((size, rest)) = raw.split_first_chunk::<2>() {
        let Some((segment, rest)) = rest.split_at_checked(u16::from_le_bytes(*size) as usize) else {
            return false;
        };
        blob.extend_from_slice(segment);
        raw = rest;
    }
    raw.is_empty()
}

/// BLOBs que o servidor mandou junto da linha que vem a seguir (protocolo 19). Vale para UMA linha:
/// o mesmo BLOB noutra linha vem de novo.
#[derive(Default)]
struct InlineBlobs {
    /// (transacao, id, conteudo), na ordem das colunas.
    entries: VecDeque<(i32, [u8; 8], Vec<u8>)>,
    bytes: usize,
}

impl InlineBlobs {
    /// Teto por linha, contando um custo fixo por BLOB. O que passa nao e guardado: a celula fica
    /// pendente e o conteudo e lido do servidor.
    const LIMIT: usize = 10 * 1024 * 1024;
    const ENTRY_COST: usize = 64;

    fn store(&mut self, trans_handle: i32, id: [u8; 8], content: Vec<u8>) {
        let cost = content.len() + Self::ENTRY_COST;
        if self.bytes + cost <= Self::LIMIT {
            self.bytes += cost;
            self.entries.push_back((trans_handle, id, content));
        }
    }

    /// O servidor manda uma copia para cada coluna que repete o BLOB: cada celula leva a sua.
    fn take(&mut self, trans_handle: i32, id: &[u8; 8]) -> Option<Vec<u8>> {
        let i = self.entries.iter().position(|(t, b, _)| *t == trans_handle && b == id)?;
        self.entries.remove(i).map(|(_, _, content)| content)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

/// Linhas de uma resposta.
pub(crate) struct Batch {
    pub(crate) rows: Vec<Vec<CellValue>>,
    pub(crate) more: bool,
    /// Celulas (linha em `rows`, coluna) que ainda tem o id do BLOB em vez do conteudo.
    pub(crate) pending: Vec<(usize, usize)>,
    /// Falha depois das linhas em `rows`.
    pub(crate) error: Option<Error>,
    /// Quanto conteudo de BLOB em linha o lote ainda aceita; o que passa fica em `pending`.
    inline_room: usize,
}

impl Batch {
    fn new(inline_room: usize) -> Batch {
        Batch { rows: Vec::new(), more: false, pending: Vec::new(), error: None, inline_room }
    }

    /// Para quem so quer o lote inteiro.
    pub(crate) fn complete(self) -> Result<Batch, Error> {
        match self.error {
            Some(e) => Err(e),
            None => Ok(self),
        }
    }
}

/// O que o servidor fez com um grupo de linhas de `execute_many`.
pub(crate) struct BatchState {
    /// Por linha executada com sucesso; `None` = contagem desconhecida.
    pub(crate) affected: Vec<Option<usize>>,
    /// A linha (dentro do grupo) em que ele parou.
    pub(crate) failure: Option<(usize, Error)>,
    /// Uma mensagem que ele nao guardou: executou menos linhas do que foi mandado.
    pub(crate) message_error: Option<Error>,
}

/// O servidor nao conhece a transacao: ela ja terminou.
const ISC_BAD_TRANS_HANDLE: u32 = 335544332;

/// Falha de protocolo (servidor fora do esperado): erro comum, nunca panic.
fn protocol_error(message: &str) -> Error {
    Error::FirebirdError(FirebirdError::new(message, 0))
}

impl WireProtocol {
    pub fn new(
        params: &ConnParams,
        option_params: &HashMap<String, String>,
    ) -> Result<WireProtocol, Error> {
        // Prazos opcionais (segundos) pela URL: sem eles nada muda para quem ja usa o driver.
        let seconds = |key: &str| -> Option<std::time::Duration> {
            option_params
                .get(key)
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
                .map(std::time::Duration::from_secs)
        };
        Ok(WireProtocol {
            write_buf: Vec::new(),
            channel: WireChannel::new(
                &params.host,
                params.port,
                seconds("connect_timeout"),
                seconds("socket_timeout"),
            )?,
            host: params.host.to_string(),
            port: params.port,
            db_handle: -1,
            protocol_version: -1,
            accept_architecture: -1,
            accept_type: 0,
            lazy_response_count: 0,
            accept_plugin_name: "".to_string(),
            auth_data: None,
            timezone: option_params["timezone"].to_string(),
            inline_blobs: InlineBlobs::default(),
            unknown_transaction: false,
            // Ja validado em `ConnParams::from_url`.
            fetch_size: option_params
                .get("fetch_size")
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_FETCH_SIZE),
        })
    }

    pub(crate) fn stream(&self) -> &std::sync::Arc<std::net::TcpStream> {
        self.channel.stream()
    }

    fn pack_u32(&mut self, n: u32) -> () {
        self.write_buf.extend_from_slice(&n.to_be_bytes());
    }

    fn pack_bytes(&mut self, b: &[u8]) -> () {
        self.pack_u32(b.len() as u32);
        self.write_buf.extend_from_slice(b);
        self.append_bytes(&[0; 3][..(4 - b.len() % 4) % 4]);
    }

    fn pack_str(&mut self, s: &str) -> () {
        self.pack_bytes(s.as_bytes());
    }

    fn append_bytes(&mut self, b: &[u8]) -> () {
        self.write_buf.extend_from_slice(b);
    }

    fn uid(
        &self,
        username: &str,
        _password: &str,
        auth_plugin_name: &str,
        wire_crypt: bool,
        client_public: &BigInt,
    ) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::new();
        let specific_data = srp::get_srp_client_public_bytes(client_public);

        v.push(CNCT_LOGIN);
        v.push(username.len() as u8);
        v.write(username.as_bytes()).unwrap();
        v.push(CNCT_PLUGIN_NAME);
        v.push(auth_plugin_name.len() as u8);
        v.write(auth_plugin_name.as_bytes()).unwrap();
        v.push(CNCT_PLUGIN_LIST);
        v.push(PLUGIN_NAME_LIST.len() as u8);
        v.write(PLUGIN_NAME_LIST.as_bytes()).unwrap();
        v.write(&specific_data).unwrap();
        v.push(CNCT_CLIENT_CRYPT);
        v.push(4);
        if wire_crypt {
            v.push(1);
        } else {
            v.push(0);
        }
        v.push(0);
        v.push(0);
        v.push(0);
        v.push(CNCT_USER_VERIFICATION);
        v.push(0);

        v
    }

    fn send_packets(&mut self) -> Result<(), Error> {
        let result = self
            .channel
            .write(&self.write_buf)
            .and_then(|_| self.channel.flush());
        // Falhou ou nao, o que estava no buffer de saida nao vale mais.
        self.write_buf.clear();
        self.write_buf.shrink_to(WRITE_BUFFER_KEEP);
        result
    }

    /// Comprimento vindo do fio acima do teto: recusa ANTES de ler e inutiliza o canal.
    fn bounded(&mut self, n: usize, max: usize) -> Result<usize, Error> {
        if n > max {
            self.channel.mark_failed();
            return Err(protocol_error("comprimento do fio acima do limite"));
        }
        Ok(n)
    }

    fn suspend_buffer(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.write_buf)
    }

    fn resume_buffer(&mut self, buf: Vec<u8>) {
        self.write_buf = buf;
    }

    fn read_u32(&mut self) -> Result<u32, Error> {
        Ok(utils::bytes_to_buint32(self.channel.view(4)?))
    }

    fn recv_packets(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        Ok(self.channel.read(n)?)
    }

    fn recv_packets_alignment(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        self.channel.view_aligned(n).map(<[u8]>::to_vec)
    }

    fn parse_status_vector(&mut self) -> Result<(HashSet<u32>, i32, String), Error> {
        let mut sql_code: i32 = 0;
        let mut gds_code: u32 = 0;
        let mut gds_codes: HashSet<u32> = HashSet::new();
        let mut message = String::new();
        // Texto do erro atual e os argumentos que ja chegaram para ele.
        let mut template = "";
        let mut args: Vec<String> = Vec::new();
        // Argumentos que seguem um isc_arg_warning pertencem ao aviso: sao consumidos para
        // manter o fluxo alinhado, mas nao viram erro, mensagem nem codigo SQL.
        let mut in_warning = false;

        let mut n = self.read_u32()?;
        while n != ISC_ARG_END {
            match n {
                ISC_ARG_GDS => {
                    gds_code = self.read_u32()?;
                    if gds_code != 0 {
                        in_warning = false;
                        gds_codes.insert(gds_code);
                        fill_message(template, &args, &mut message);
                        template = errmsgs::error_message_by_id(gds_code);
                        args.clear();
                    }
                }
                ISC_ARG_WARNING => {
                    // Mesmo formato do isc_arg_gds (codigo de 4 bytes).
                    let code = self.read_u32()?;
                    if code != 0 {
                        in_warning = true;
                    }
                }
                ISC_ARG_NUMBER => {
                    let num = self.read_u32()? as i32;
                    if !in_warning {
                        if gds_code == 335544436 {
                            sql_code = num;
                        }
                        args.push(num.to_string());
                    }
                }
                ISC_ARG_STRING => {
                    let nbytes = self.read_u32()? as usize;
                    let nbytes = self.bounded(nbytes, MAX_TEXT)?;
                    let s = utils::bytes_to_str(self.channel.view_aligned(nbytes)?);
                    if !in_warning {
                        args.push(s);
                    }
                }
                ISC_ARG_INTERPRETED => {
                    let nbytes = self.read_u32()? as usize;
                    let nbytes = self.bounded(nbytes, MAX_TEXT)?;
                    let s = utils::bytes_to_str(self.channel.view_aligned(nbytes)?);
                    if !in_warning {
                        fill_message(std::mem::take(&mut template), &args, &mut message);
                        args.clear();
                        message.push_str(&s);
                    }
                }
                ISC_ARG_SQL_STATE => {
                    let nbytes = self.read_u32()? as usize;
                    let nbytes = self.bounded(nbytes, MAX_TEXT)?;
                    self.recv_packets_alignment(nbytes)?; // skip status code
                }
                ISC_ARG_UNIX | ISC_ARG_WIN32 | ISC_ARG_NEXT_MACH => {
                    // Codigo de erro do sistema operacional: um inteiro.
                    self.recv_packets(4)?;
                }
                _ => {
                    // Tag que o XDR do Firebird nao define: nao ha como saber quantos bytes
                    // ela ocupa, entao o resto do fluxo nao e confiavel.
                    self.channel.mark_failed();
                    return Err(protocol_error("argumento desconhecido no status vector"));
                }
            }

            n = self.read_u32()?;
        }

        fill_message(template, &args, &mut message);

        Ok((gds_codes, sql_code, message))
    }

    pub(crate) fn parse_op_response(&mut self) -> Result<(i32, Vec<u8>, Vec<u8>), Error> {
        let h: i32 = self.read_u32()? as i32;
        let oid: Vec<u8> = self.recv_packets(8)?;
        let nbytes = self.read_u32()? as usize;
        let nbytes = self.bounded(nbytes, MAX_RESPONSE_BUF)?;
        let buf: Vec<u8> = self.recv_packets_alignment(nbytes)?;

        let (gds_codes, sql_code, message) = self.parse_status_vector()?;

        self.unknown_transaction = gds_codes.contains(&ISC_BAD_TRANS_HANDLE);
        if gds_codes.len() > 0 || sql_code != 0 {
            Err(Error::FirebirdError(FirebirdError::new(&message, sql_code)))
        } else {
            Ok((h, oid, buf))
        }
    }

    pub fn parse_connect_response(
        &mut self,
        username: &str,
        password: &str,
        options: &HashMap<String, String>,
        client_public: &BigInt,
        client_secret: &BigInt,
    ) -> Result<(), Error> {
        let mut opcode = self.read_u32()?;
        while opcode == OP_DUMMY {
            opcode = self.read_u32()?;
        }

        if opcode == OP_REJECT {
            return Err(Error::FirebirdError(FirebirdError::new("op_reject", 0)));
        }
        if opcode == OP_RESPONSE {
            self.parse_op_response()?; // error
            return Err(protocol_error("op_response sem erro no lugar do aceite da conexao"));
        }

        self.recv_packets(3)?;
        self.protocol_version = self.recv_packets(1)?[0] as i32;
        self.accept_architecture = self.read_u32()? as i32;
        self.accept_type = self.read_u32()?;

        if !(opcode == OP_COND_ACCEPT || opcode == OP_ACCEPT_DATA) {
            return Err(protocol_error("operacao inesperada no aceite da conexao"));
        }

        let mut ln: usize = self.read_u32()? as usize;
        ln = self.bounded(ln, MAX_HANDSHAKE_FIELD)?;
        let mut data = self.recv_packets_alignment(ln)?;

        ln = self.read_u32()? as usize;
        ln = self.bounded(ln, MAX_HANDSHAKE_FIELD)?;
        self.accept_plugin_name =
            String::from_utf8_lossy(&self.recv_packets_alignment(ln)?).to_string();

        // is_authenticated == 0
        if self.read_u32()? != 0 {
            return Err(protocol_error("servidor respondeu ja autenticado"));
        }

        // skip keys
        ln = self.read_u32()? as usize;
        ln = self.bounded(ln, MAX_HANDSHAKE_FIELD)?;
        self.recv_packets_alignment(ln)?;

        // O aceite inteiro vem SEM compressao; ela vale da proxima resposta em diante (o servidor
        // liga depois do envio) e antes da cifra (comprime e depois cifra).
        let want_compress = options.get("compress").map_or(false, |v| v == "true" || v == "1");
        if want_compress && (self.accept_type & PFLAG_COMPRESS) != 0 {
            debug_print!("Wire compression enabled (before crypt)");
            self.channel.enable_compression();
        }

        if self.accept_plugin_name != "Srp" && self.accept_plugin_name != "Srp256" {
            return Err(protocol_error("plugin de autenticacao nao suportado"));
        }

        if data.len() == 0 {
            self.op_cont_auth(&utils::big_int_to_bytes(client_public))?;
            let mut reply = self.read_u32()?;
            while reply == OP_DUMMY {
                reply = self.read_u32()?;
            }
            if reply == OP_RESPONSE {
                // Recusa do servidor (usuario inexistente, plugin nao aceito): erro dele.
                self.parse_op_response()?;
                return Err(protocol_error("op_response sem erro na autenticacao"));
            }
            if reply != OP_CONT_AUTH {
                self.channel.mark_failed();
                return Err(protocol_error("op_cont_auth esperado na autenticacao"));
            }

            ln = utils::bytes_to_buint32(&self.recv_packets_alignment(4)?) as usize;
        ln = self.bounded(ln, MAX_HANDSHAKE_FIELD)?;
            data = self.recv_packets_alignment(ln)?;

            ln = utils::bytes_to_buint32(&self.recv_packets_alignment(4)?) as usize;
        ln = self.bounded(ln, MAX_HANDSHAKE_FIELD)?;
            self.recv_packets_alignment(ln)?; // plugin_name

            ln = utils::bytes_to_buint32(&self.recv_packets_alignment(4)?) as usize;
        ln = self.bounded(ln, MAX_HANDSHAKE_FIELD)?;
            self.recv_packets_alignment(ln)?; // plugin_name_list

            // skip keys
            ln = self.read_u32()? as usize;
        ln = self.bounded(ln, MAX_HANDSHAKE_FIELD)?;
            self.recv_packets_alignment(ln)?;
        }
        // Dados de autenticacao do servidor: [u16 tamanho do sal][sal][u16][B em hexa]. Servidor
        // que manda menos (ou nada) e erro de autenticacao, nunca panic.
        if data.len() < 2 {
            return Err(protocol_error("dados de autenticacao vazios"));
        }
        ln = utils::bytes_to_uint16(&data[..2]) as usize;
        if data.len() < 4 + ln {
            return Err(protocol_error("dados de autenticacao truncados"));
        }
        let servre_salt = &data[2..2 + ln];
        let server_public = parse_server_public(&data[2 + ln..])
            .ok_or_else(|| protocol_error("chave publica do servidor invalida"))?;
        let (auth_data, session_key) = srp::get_client_proof(
            &username.to_uppercase(),
            password,
            servre_salt,
            client_public,
            &server_public,
            &client_secret,
            &self.accept_plugin_name,
        )
        .map_err(protocol_error)?;

        let (encrypt_plugin, nonce) = if opcode == OP_COND_ACCEPT {
            self.op_cont_auth(&auth_data)?;
            let (_, _, buf) = self.op_response()?;
            utils::guess_wire_crypt(&buf).map_err(protocol_error)?
        } else {
            (Vec::new(), Vec::new())
        };
        if encrypt_plugin != b"" && options["wire_crypt"] == "true" && session_key != b"" {
            self.op_crypt(&encrypt_plugin)?;
            self.channel
                .set_crypt_key(&encrypt_plugin, &session_key, &nonce)?;
            self.op_response()?;
        } else {
            self.auth_data = Some(auth_data); // use in op_attach(), op_create()
        }

        Ok(())
    }

    pub fn parse_xsqlda(
        &mut self,
        buf: &[u8],
        stmt_handle: i32,
    ) -> Result<(u32, Vec<XSQLVar>), Error> {
        let (stmt_type, mut xsqlda, mut next_index) =
            parse_describe_first(buf).map_err(|m| self.describe_fail(m))?;
        let mut rounds = 0;
        while next_index > 0 {
            // O servidor truncou: pede o resto a partir do indice. Sem progresso ou voltas
            // demais e resposta de servidor fora do protocolo.
            rounds += 1;
            if rounds > xsqlda.len() + 2 {
                return Err(self.describe_fail(MALFORMED));
            }
            let mut vars: Vec<u8> = Vec::new();
            vars.push(ISC_INFO_SQL_SQLDA_START);
            vars.push(2);
            vars.write(&utils::int16_to_bytes(next_index as u16))?;
            vars.write(&info_sql_select_describe_vars())?;
            self.op_info_sql(stmt_handle, &vars)?;
            let (_, _, more) = self.op_response()?;
            let previous = next_index;
            next_index = parse_describe_more(&more, &mut xsqlda)
                .map_err(|m| self.describe_fail(m))?;
            if next_index > 0 && next_index <= previous {
                return Err(self.describe_fail(MALFORMED));
            }
        }
        validate_columns(&xsqlda).map_err(|m| self.describe_fail(m))?;
        Ok((stmt_type, xsqlda))
    }

    /// Describe fora do protocolo: erro comum e canal inutilizado (o resto do fio nao e confiavel).
    fn describe_fail(&mut self, message: &str) -> Error {
        self.channel.mark_failed();
        protocol_error(message)
    }

    /// Contagem de registros do statement (`isc_info_sql_records`), pelo buffer (3o item do
    /// op_response; o 2o e o oid). SELECT: linhas lidas; DML: o contador do tipo do statement (0 se ausente).
    pub fn rowcount(&mut self, stmt_handle: i32, stmt_type: u32) -> Result<usize, Error> {
        self.op_info_sql(stmt_handle, &[ISC_INFO_SQL_RECORDS])?;
        let (_, _, buf) = self.op_response()?;
        Ok(match parse_records(&buf) {
            Some(c) if stmt_type == ISC_INFO_SQL_STMT_SELECT => c.select as usize,
            Some(c) => c.for_statement(stmt_type).unwrap_or(0) as usize,
            None => 0,
        })
    }

    /// INSERT/UPDATE/DELETE: execute e pedido da contagem de registros no MESMO envio (nenhuma
    /// ida e volta a mais). As duas respostas sao sempre consumidas (o fio fica alinhado mesmo
    /// se o execute falhar) e o erro do execute prevalece; contagem que nao deu para obter e
    /// `None` (desconhecida), a nao ser que o canal tenha falhado.
    pub fn execute_dml(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        stmt_type: u32,
    ) -> Result<Option<usize>, Error> {
        let counts = matches!(
            stmt_type,
            ISC_INFO_SQL_STMT_INSERT | ISC_INFO_SQL_STMT_UPDATE | ISC_INFO_SQL_STMT_DELETE
        );
        self.pack_execute(stmt_handle, trans_handle, params)?;
        if !counts {
            self.send_packets()?;
            self.op_response()?;
            // DDL e afins nao alteram linhas: zero e a resposta certa, nao um palpite.
            return Ok(Some(0));
        }
        self.op_info_sql(stmt_handle, &[ISC_INFO_SQL_RECORDS])?;
        let execute = self.op_response();
        if let Err(e) = &execute
            && (self.channel.is_failed() || !matches!(e, Error::FirebirdError(_)))
        {
            return Err(execute.unwrap_err());
        }
        let info = self.op_response();
        execute?;
        match info {
            // Contagem ausente/malformada ou erro SQL no pedido dela: DESCONHECIDA (None), nunca 0.
            // Exige o contador do TIPO do statement: sem ele a contagem e desconhecida.
            Ok((_, _, buf)) => Ok(parse_records(&buf)
                .and_then(|c| c.for_statement(stmt_type))
                .map(|n| n as usize)),
            Err(e) if self.channel.is_failed() => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// Statement com saida de uma linha so (EXECUTE PROCEDURE com RETURNING, INSERT/UPDATE/DELETE
    /// ... RETURNING): op_execute2 + op_sql_response. Vazio = nenhuma linha devolvida.
    pub fn execute_singleton(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        blr: &[u8],
        xsqlda: &[XSQLVar],
    ) -> Result<Batch, Error> {
        self.op_execute2(stmt_handle, trans_handle, params, blr)?;
        let answer = self.op_sql_response(trans_handle, xsqlda)?;
        self.op_response()?;
        Ok(answer)
    }

    pub fn get_blob_segments(
        &mut self,
        blob_id: &Vec<u8>,
        trans_handle: i32,
    ) -> Result<Vec<u8>, Error> {
        // O buffer de saida suspenso volta SEMPRE, inclusive em erro.
        let saved = self.suspend_buffer();
        let result = self.read_blob(blob_id, trans_handle);
        self.resume_buffer(saved);
        result
    }

    fn is_lazy(&self) -> bool {
        (self.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND
    }

    fn read_blob(&mut self, blob_id: &[u8], trans_handle: i32) -> Result<Vec<u8>, Error> {
        // Com respostas adiadas o 1o pedaco vai pedido junto com a abertura.
        let first = usize::from(self.is_lazy());
        self.pack_open_blob2(blob_id, trans_handle);
        self.pack_get_segments(LAST_OBJECT, first);
        self.send_packets()?;
        let blob_handle = match self.op_response() {
            Ok((handle, _, _)) => handle,
            Err(e) => {
                self.skip_responses(first);
                return Err(e);
            }
        };
        match self.read_blob_segments(blob_handle, first) {
            Ok(blob) => {
                self.close_blob(blob_handle)?;
                Ok(blob)
            }
            Err(e) => {
                // Erro no meio: o handle nao fica aberto no servidor ate o fim da transacao.
                self.close_blob_best_effort(blob_handle);
                Err(e)
            }
        }
    }

    /// Le ate o fim; `requested` pedacos ja foram pedidos.
    fn read_blob_segments(&mut self, blob_handle: i32, mut requested: usize) -> Result<Vec<u8>, Error> {
        let mut blob: Vec<u8> = Vec::new();
        let mut finished = false;
        let mut empty_in_a_row = 0;
        loop {
            // O grupo inteiro e lido antes de qualquer outra coisa.
            for left in (0..requested).rev() {
                let (state, _, buf) = match self.op_response() {
                    Ok(answer) => answer,
                    Err(e) => {
                        self.skip_responses(left);
                        return Err(e);
                    }
                };
                if !append_segments(&buf, &mut blob) {
                    return Err(self.describe_fail("segmento de BLOB truncado"));
                }
                if blob.len() > MAX_BLOB_BYTES {
                    return Err(self.describe_fail("BLOB acima do limite"));
                }
                // 2 = fim, e os pedacos desta resposta valem; os pedidos seguintes voltam vazios.
                finished |= state == 2;
                empty_in_a_row = if buf.is_empty() { empty_in_a_row + 1 } else { 0 };
            }
            if finished {
                return Ok(blob);
            }
            // Servidor que nao manda nada e nao termina nao prende o laco.
            if empty_in_a_row >= MAX_EMPTY_ANSWERS {
                return Err(self.describe_fail("BLOB sem progresso"));
            }
            requested = BLOB_READ_GROUP;
            self.pack_get_segments(blob_handle, requested);
            self.send_packets()?;
        }
    }

    /// Le e descarta `n` respostas que ja nao interessam (depois de um erro), com prazo mesmo sem
    /// prazo de socket. Falha de rede ou de protocolo inutiliza o canal, como sempre.
    fn skip_responses(&mut self, n: usize) {
        if n == 0 || self.channel.is_failed() {
            return;
        }
        self.channel.ensure_read_timeout(LEFTOVER_TIMEOUT);
        for _ in 0..n {
            let _ = self.op_response();
        }
        self.end_cleanup();
    }

    /// Prazo das respostas que ainda se espera depois de um erro; volte com `end_cleanup`.
    pub(crate) fn begin_leftovers(&mut self) {
        self.channel.ensure_read_timeout(LEFTOVER_TIMEOUT);
    }

    /// Abre o lote nativo no statement. `open` diz se o servidor o aceitou. `Ok` sem `open` =
    /// formato recusado, com o canal bom e nenhuma linha enviada.
    pub(crate) fn open_batch(&mut self, stmt_handle: i32, blr: &[u8], length: usize, open: &mut bool) -> Result<(), Error> {
        debug_print!("op_batch_create()");
        self.pack_u32(OP_BATCH_CREATE);
        self.pack_u32(stmt_handle as u32);
        self.pack_bytes(blr);
        self.pack_u32(length as u32);
        self.pack_bytes(&[1, 2, 4, 0, 0, 0, 1, 0, 0, 0]); // versao 1; TAG_RECORD_COUNTS = 1
        let lazy = self.is_lazy();
        if lazy {
            // O servidor adia a resposta do lote: este pedido a puxa.
            self.op_info_database(&[ISC_INFO_END])?;
        } else {
            self.send_packets()?;
        }
        let created = self.op_response();
        *open = created.is_ok();
        if self.channel.is_failed() {
            return created.map(|_| ());
        }
        if lazy {
            self.op_response()?;
        }
        Ok(())
    }

    /// Monta o pedido sem enviar: sai junto com o proximo.
    pub(crate) fn pack_batch_release(&mut self, stmt_handle: i32) {
        self.pack_u32(OP_BATCH_RLS);
        self.pack_u32(stmt_handle as u32);
    }

    /// Manda as linhas de `rows` (ate `per_packet` por mensagem) e as executa. `executing` = o
    /// pedido de execucao saiu; dai em diante um `Err` deixa as linhas indeterminadas.
    pub(crate) fn execute_batch_group(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        rows: std::ops::Range<usize>,
        per_packet: usize,
        executing: &mut bool,
        append_message: impl Fn(usize, &mut Vec<u8>),
    ) -> Result<BatchState, Error> {
        debug_print!("op_batch_msg()");
        self.channel.ensure_write_timeout(SEND_TIMEOUT);
        let lazy = self.is_lazy();
        let mut deferred = 0;
        for start in rows.clone().step_by(per_packet) {
            let end = rows.end.min(start + per_packet);
            self.pack_u32(OP_BATCH_MSG);
            self.pack_u32(stmt_handle as u32);
            self.pack_u32((end - start) as u32);
            for row in start..end {
                append_message(row, &mut self.write_buf);
            }
            if !lazy {
                self.send_packets()?;
                self.op_response()?;
                continue;
            }
            deferred += 1;
            // A ultima mensagem sai junto com o pedido de execucao.
            if end < rows.end {
                self.send_packets()?;
            }
        }
        *executing = true;
        self.pack_u32(OP_BATCH_EXEC);
        self.pack_u32(stmt_handle as u32);
        self.pack_u32(trans_handle as u32);
        self.send_packets()?;
        self.channel.restore_timeouts();

        // As confirmacoes das mensagens vem antes da resposta da execucao. O erro de uma delas
        // nunca e descartado, e a execucao ainda responde depois dele.
        let mut message_error = None;
        for _ in 0..deferred {
            if let Err(e) = self.op_response() {
                if self.channel.is_failed() {
                    return Err(e);
                }
                message_error.get_or_insert(e);
            }
        }
        match self.next_opcode()? {
            OP_BATCH_CS => self.read_batch_state(stmt_handle, rows.len(), message_error),
            OP_RESPONSE => {
                self.parse_op_response()?;
                self.channel.mark_failed();
                Err(protocol_error("execucao do lote respondida sem o estado das linhas"))
            }
            _ => {
                self.channel.mark_failed();
                Err(protocol_error("opcode inesperado na resposta do lote"))
            }
        }
    }

    /// Le o estado de um lote de `sent` linhas, que para na primeira com erro. Tudo o que ele diz e
    /// conferido: incoerencia inutiliza o canal.
    fn read_batch_state(&mut self, stmt_handle: i32, sent: usize, message_error: Option<Error>) -> Result<BatchState, Error> {
        const BARE: &str = "linha recusada pelo servidor, sem detalhe";
        let handle = self.read_u32()? as i32;
        let processed = self.read_u32()? as usize;
        let counts = self.read_u32()? as usize;
        let detailed = self.read_u32()? as usize;
        let bare = self.read_u32()? as usize;
        let one_failure_at_most = matches!((detailed, bare), (0, 0) | (1, 0) | (0, 1));
        if handle != stmt_handle || processed > sent || counts != processed || !one_failure_at_most {
            return self.incoherent_batch_state();
        }
        let mut affected = Vec::with_capacity(processed);
        let mut last_failed = false;
        for row in 0..processed {
            affected.push(match self.read_u32()? as i32 {
                -2 => None, // executada; contagem desconhecida
                -1 if row + 1 == processed => {
                    last_failed = true;
                    None
                }
                n if n >= 0 => Some(n as usize),
                _ => return self.incoherent_batch_state(),
            });
        }
        let mut failure = None;
        if detailed + bare == 1 {
            let row = self.read_u32()? as usize;
            let (message, sql_code) = if detailed == 1 {
                let (_, sql_code, message) = self.parse_status_vector()?;
                (message, sql_code)
            } else {
                (BARE.to_owned(), 0)
            };
            if row + 1 != processed {
                return self.incoherent_batch_state();
            }
            failure = Some((row, Error::FirebirdError(FirebirdError::new(&message, sql_code))));
        } else if last_failed {
            failure = Some((processed - 1, protocol_error(BARE)));
        }
        if failure.is_some() {
            affected.pop(); // a que falhou
        } else if processed < sent && message_error.is_none() {
            return self.incoherent_batch_state();
        }
        Ok(BatchState { affected, failure, message_error })
    }

    fn incoherent_batch_state(&mut self) -> Result<BatchState, Error> {
        self.channel.mark_failed();
        Err(protocol_error("estado do lote incoerente com as linhas enviadas"))
    }

    /// Le as `n` respostas de um grupo, todas; devolve o primeiro erro.
    fn read_responses(&mut self, n: usize) -> Result<(), Error> {
        for left in (0..n).rev() {
            if let Err(e) = self.op_response() {
                self.skip_responses(left);
                return Err(e);
            }
        }
        Ok(())
    }

    fn close_blob(&mut self, blob_handle: i32) -> Result<(), Error> {
        self.pack_close_blob(blob_handle);
        self.send_packets()?;
        if self.is_lazy() {
            self.lazy_response_count += 1;
        } else {
            self.op_response()?;
        }
        Ok(())
    }

    fn close_blob_best_effort(&mut self, blob_handle: i32) {
        if self.channel.is_failed() {
            return;
        }
        self.begin_cleanup();
        let _ = self.close_blob(blob_handle);
        self.end_cleanup();
    }

    pub fn op_connect(
        &mut self,
        db_name: &str,
        username: &str,
        password: &str,
        options: &HashMap<String, String>,
        client_public: &BigInt,
    ) -> Result<(), Error> {
        debug_print!("op_connect()");

        // Build protocol entries
        // Format: version(4), arch(4), min_type(4), max_type(4), weight(4)
        let protocols = protocol_list(options);

        self.pack_u32(OP_CONNECT);
        self.pack_u32(OP_ATTACH);
        self.pack_u32(3); // CONNECT_VERSION3
        self.pack_u32(1); // Arch Type(GENERIC)
        self.pack_str(db_name);
        self.pack_u32(protocols.len() as u32); // protocol count
        self.pack_bytes(&self.uid(
            &username,
            password,
            &options["auth_plugin_name"],
            options["wire_crypt"] == "true",
            client_public,
        ));

        for p in protocols {
            self.append_bytes(&p);
        }
        self.send_packets()?;

        Ok(())
    }

    pub fn op_create(
        &mut self,
        db_name: &str,
        username: &str,
        _password: &str,
        role: &str,
        page_size: u32,
    ) -> Result<(), Error> {
        debug_print!("op_create()");
        let encode = b"UTF8";

        let mut dpb: Vec<u8> = Vec::new();
        dpb.push(ISC_DPB_VERSION1);
        dpb.push(ISC_DPB_SET_DB_CHARSET);
        dpb.push(encode.len() as u8);
        dpb.write(encode)?;
        dpb.push(ISC_DPB_LC_CTYPE);
        dpb.push(encode.len() as u8);
        dpb.write(encode)?;

        dpb.push(ISC_DPB_USER_NAME);
        dpb.push(username.len() as u8);
        dpb.write(username.as_bytes())?;

        if role != "" {
            dpb.push(ISC_DPB_SQL_ROLE_NAME);
            dpb.push(role.len() as u8);
            dpb.write(role.as_bytes())?;
        }

        dpb.push(ISC_DPB_SQL_DIALECT);
        dpb.write(&[4, 3, 0, 0, 0])?;
        dpb.push(ISC_DPB_FORCE_WRITE);
        dpb.write(&[4, 1, 0, 0, 0])?;
        dpb.push(ISC_DPB_OVERWRITE);
        dpb.write(&[4, 1, 0, 0, 0])?;
        dpb.push(ISC_DPB_PAGE_SIZE);
        dpb.push(4);
        dpb.write(&utils::uint32_to_bytes(page_size))?;

        if let Some(data) = &self.auth_data {
            let specific_auth_data = hex::encode(data);
            dpb.push(ISC_DPB_SPECIFIC_AUTH_DATA);
            dpb.push(specific_auth_data.len() as u8);
            dpb.write(&specific_auth_data.as_bytes())?;
        }
        if &self.timezone != "" {
            dpb.push(ISC_DPB_SESSION_TIME_ZONE);
            dpb.push(self.timezone.len() as u8);
            dpb.write(&self.timezone.as_bytes())?;
        }

        self.pack_u32(OP_CREATE);
        self.pack_u32(0); // Database Object ID
        self.pack_str(db_name);
        self.pack_bytes(&dpb);
        self.send_packets()?;

        Ok(())
    }

    pub fn op_attach(
        &mut self,
        db_name: &str,
        username: &str,
        _password: &str,
        role: &str,
    ) -> Result<(), Error> {
        debug_print!("op_attach()");
        let encode = b"UTF8";

        let mut dpb: Vec<u8> = Vec::new();
        dpb.push(ISC_DPB_VERSION1);

        dpb.push(ISC_DPB_SQL_DIALECT);
        dpb.write(&[4, 3, 0, 0, 0])?;

        dpb.push(ISC_DPB_LC_CTYPE);
        dpb.push(encode.len() as u8);
        dpb.write(encode)?;

        dpb.push(ISC_DPB_USER_NAME);
        dpb.push(username.len() as u8);
        dpb.write(username.as_bytes())?;
        if role != "" {
            dpb.push(ISC_DPB_SQL_ROLE_NAME);
            dpb.push(role.len() as u8);
            dpb.write(role.as_bytes())?;
        }

        if let Some(data) = &self.auth_data {
            let specific_auth_data = hex::encode(data);
            dpb.push(ISC_DPB_SPECIFIC_AUTH_DATA);
            dpb.push(specific_auth_data.len() as u8);
            dpb.write(&specific_auth_data.as_bytes())?;
        }
        if &self.timezone != "" {
            dpb.push(ISC_DPB_SESSION_TIME_ZONE);
            dpb.push(self.timezone.len() as u8);
            dpb.write(&self.timezone.as_bytes())?;
        }

        self.pack_u32(OP_ATTACH);
        self.pack_u32(0); // Database Object ID
        self.pack_str(db_name);
        self.pack_bytes(&dpb);
        self.send_packets()?;

        Ok(())
    }

    pub fn op_cont_auth(&mut self, auth_data: &Vec<u8>) -> Result<(), Error> {
        debug_print!("op_cont_auth()");
        self.pack_u32(OP_CONT_AUTH);
        self.pack_bytes(&hex::encode(auth_data).as_bytes());
        self.pack_str(&self.accept_plugin_name.to_string());
        self.pack_str(PLUGIN_NAME_LIST);
        self.pack_str("");
        self.send_packets()?;

        Ok(())
    }

    pub fn op_crypt(&mut self, plugin: &Vec<u8>) -> Result<(), Error> {
        debug_print!("op_crypt()");
        self.pack_u32(OP_CRYPT);
        self.pack_bytes(plugin);
        self.pack_str("Symmetric");
        self.send_packets()?;

        Ok(())
    }

    pub fn op_drop_database(&mut self) -> Result<(), Error> {
        debug_print!("op_drop_database()");
        self.pack_u32(OP_DROP_DATABASE);
        self.pack_u32(self.db_handle as u32);
        self.send_packets()?;

        Ok(())
    }

    pub fn op_transaction(&mut self, is_autocommit: bool) -> Result<(), Error> {
        debug_print!("op_transaction()");
        let tpb: Vec<u8> = if is_autocommit {
            vec![
                ISC_TPB_VERSION3,
                ISC_TPB_WRITE,
                ISC_TPB_WAIT,
                ISC_TPB_AUTOCOMMIT,
            ]
        } else {
            vec![
                ISC_TPB_VERSION3,
                ISC_TPB_WRITE,
                ISC_TPB_WAIT,
                ISC_TPB_READ_COMMITTED,
                ISC_TPB_NO_REC_VERSION,
            ]
        };

        self.pack_u32(OP_TRANSACTION);
        self.pack_u32(self.db_handle as u32);
        self.pack_bytes(&tpb);
        self.send_packets()?;

        Ok(())
    }

    /// Start a transaction with custom options (isolation level, lock wait, etc.)
    pub fn op_transaction_with_options(&mut self, options: &crate::transaction::TransactionOptions) -> Result<(), Error> {
        debug_print!("op_transaction_with_options()");
        let tpb = Self::tpb(options);

        self.pack_u32(OP_TRANSACTION);
        self.pack_u32(self.db_handle as u32);
        self.pack_bytes(&tpb);
        self.send_packets()?;

        Ok(())
    }

    /// Build Transaction Parameter Block (TPB) from options
    pub(crate) fn tpb(options: &crate::transaction::TransactionOptions) -> Vec<u8> {
        use crate::transaction::{IsolationLevel, LockWait};

        let mut tpb = vec![ISC_TPB_VERSION3];

        // Modo de acesso: os niveis *ReadOnly SEMPRE impoem leitura (antes dependiam de a
        // flag `read_only` estar ligada tambem e saiam como WRITE).
        let read_only = options.read_only
            || matches!(
                options.isolation_level,
                IsolationLevel::ReadCommittedReadOnly | IsolationLevel::SnapshotReadOnly
            );
        if read_only {
            tpb.push(ISC_TPB_READ);
        } else {
            tpb.push(ISC_TPB_WRITE);
        }

        // Lock wait behavior
        match options.lock_wait {
            LockWait::Wait => tpb.push(ISC_TPB_WAIT),
            LockWait::NoWait => tpb.push(ISC_TPB_NOWAIT),
            LockWait::Timeout(secs) => {
                tpb.push(ISC_TPB_LOCK_TIMEOUT);
                // Lock timeout is sent as 4-byte little-endian integer
                tpb.push(4); // length
                tpb.extend_from_slice(&(secs as i32).to_le_bytes());
            }
        }

        // Isolation level
        match options.isolation_level {
            IsolationLevel::ReadCommitted => {
                tpb.push(ISC_TPB_READ_COMMITTED);
                tpb.push(ISC_TPB_REC_VERSION);
            }
            IsolationLevel::ReadCommittedNoRecVersion => {
                tpb.push(ISC_TPB_READ_COMMITTED);
                tpb.push(ISC_TPB_NO_REC_VERSION);
            }
            IsolationLevel::ReadCommittedReadOnly => {
                tpb.push(ISC_TPB_READ_COMMITTED);
                tpb.push(ISC_TPB_REC_VERSION);
                // read_only flag already handled above
            }
            IsolationLevel::Snapshot => {
                tpb.push(ISC_TPB_CONCURRENCY);
            }
            IsolationLevel::SnapshotReadOnly => {
                tpb.push(ISC_TPB_CONCURRENCY);
                // read_only flag already handled above
            }
            IsolationLevel::Serializable => {
                tpb.push(ISC_TPB_CONSISTENCY);
            }
            IsolationLevel::ReadConsistency => {
                // read consistency e um modo do read committed (isc_tpb_read_committed +
                // isc_tpb_read_consistency), nao um nivel isolado.
                tpb.push(ISC_TPB_READ_COMMITTED);
                tpb.push(ISC_TPB_READ_CONSISTENCY);
            }
        }

        tpb
    }

    /// Monta o pedido sem enviar: sai junto com o proximo.
    pub(crate) fn pack_commit(&mut self, trans_handle: i32) {
        debug_print!("op_commit()");
        self.pack_u32(OP_COMMIT);
        self.pack_u32(trans_handle as u32);
    }

    pub fn op_commit(&mut self, trans_handle: i32) -> Result<(), Error> {
        self.pack_commit(trans_handle);
        self.send_packets()
    }

    pub fn op_commit_retaining(&mut self, trans_handle: i32) -> Result<(), Error> {
        debug_print!("op_commit_retaining()");
        self.pack_u32(OP_COMMIT_RETAINING);
        self.pack_u32(trans_handle as u32);
        self.send_packets()?;

        Ok(())
    }

    pub fn op_rollback(&mut self, trans_handle: i32) -> Result<(), Error> {
        debug_print!("op_rollback()");
        self.pack_u32(OP_ROLLBACK);
        self.pack_u32(trans_handle as u32);
        self.send_packets()?;

        Ok(())
    }

    pub fn op_rollback_retaining(&mut self, trans_handle: i32) -> Result<(), Error> {
        debug_print!("op_rollback_retaining()");
        self.pack_u32(OP_ROLLBACK_RETAINING);
        self.pack_u32(trans_handle as u32);
        self.send_packets()?;

        Ok(())
    }

    /// Monta o pedido sem enviar: sai junto com o proximo.
    pub(crate) fn pack_allocate_statement(&mut self) {
        debug_print!("op_allocate_statement()");
        self.pack_u32(OP_ALLOCATE_STATEMENT);
        self.pack_u32(self.db_handle as u32);
    }

    pub fn op_allocate_statement(&mut self) -> Result<(), Error> {
        self.pack_allocate_statement();
        self.send_packets()
    }

    pub fn op_info_transaction(&mut self, trans_handle: i32, b: &[u8]) -> Result<(), Error> {
        debug_print!("op_info_transaction()");
        self.pack_u32(OP_INFO_TRANSACTION);
        self.pack_u32(trans_handle as u32);
        self.pack_u32(0);
        self.pack_bytes(b);
        self.pack_u32(BUFFER_LEN);
        self.send_packets()?;

        Ok(())
    }

    pub fn op_info_database(&mut self, bs: &[u8]) -> Result<(), Error> {
        debug_print!("op_info_database()");
        self.pack_u32(OP_INFO_DATABASE);
        self.pack_u32(self.db_handle as u32);
        self.pack_u32(0);
        self.pack_bytes(bs);
        self.pack_u32(BUFFER_LEN);
        self.send_packets()?;

        Ok(())
    }

    /// Monta o pedido sem enviar: sai junto com o proximo.
    pub(crate) fn pack_free_statement(&mut self, stmt_handle: i32, mode: i32) {
        debug_print!("op_free_statement()");
        self.pack_u32(OP_FREE_STATEMENT);
        self.pack_u32(stmt_handle as u32);
        self.pack_u32(mode as u32);
    }

    pub fn op_free_statement(&mut self, stmt_handle: i32, mode: i32) -> Result<(), Error> {
        self.pack_free_statement(stmt_handle, mode);
        self.send_packets()
    }

    /// Monta o pedido sem enviar: sai junto com o proximo.
    pub(crate) fn pack_prepare_statement(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        query: &str,
    ) -> Result<(), Error> {
        debug_print!("op_prepare_statement():{}", query);
        let mut bs: Vec<u8> = Vec::new();
        bs.push(ISC_INFO_SQL_STMT_TYPE);
        bs.extend_from_slice(&info_sql_select_describe_vars());

        self.pack_u32(OP_PREPARE_STATEMENT);
        self.pack_u32(trans_handle as u32);
        self.pack_u32(stmt_handle as u32);
        self.pack_u32(3); // dialect = 3
        self.pack_str(query);
        self.pack_bytes(&bs);
        self.pack_u32(BUFFER_LEN);
        Ok(())
    }

    pub fn op_prepare_statement(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        query: &str,
    ) -> Result<(), Error> {
        self.pack_prepare_statement(stmt_handle, trans_handle, query)?;
        self.send_packets()
    }

    /// Monta o pedido sem enviar: sai junto com o proximo.
    pub(crate) fn pack_info_sql(&mut self, stmt_handle: i32, vars: &[u8]) {
        debug_print!("op_info_sql()");
        self.pack_u32(OP_INFO_SQL);
        self.pack_u32(stmt_handle as u32);
        self.pack_u32(0);
        self.pack_bytes(&vars);
        self.pack_u32(BUFFER_LEN);
    }

    pub fn op_info_sql(&mut self, stmt_handle: i32, vars: &[u8]) -> Result<(), Error> {
        self.pack_info_sql(stmt_handle, vars);
        self.send_packets()
    }

    /// Monta o pedido sem enviar: sai junto com o proximo.
    pub(crate) fn pack_execute(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
    ) -> Result<(), Error> {
        debug_print!("op_execute()");

        // Pre-process blob parameters BEFORE building the execute packet
        // This creates blobs via separate network operations first
        let processed_params = self.preprocess_blob_params(params, trans_handle)?;

        self.pack_u32(OP_EXECUTE);
        self.pack_u32(stmt_handle as u32);
        self.pack_u32(trans_handle as u32);

        if processed_params.len() == 0 {
            self.pack_u32(0);
            self.pack_u32(0);
            self.pack_u32(0);
        } else {
            let (values, blr) = self.params_to_blr(&processed_params)?;
            self.pack_bytes(&blr);
            self.pack_u32(0);
            self.pack_u32(1);
            self.append_bytes(&values);
        }
        self.pack_execute_extras();
        Ok(())
    }

    pub fn op_execute(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
    ) -> Result<(), Error> {
        self.pack_execute(stmt_handle, trans_handle, params)?;
        self.send_packets()
    }

    /// Campos do fim de `op_execute`/`op_execute2`, conforme o protocolo.
    fn pack_execute_extras(&mut self) {
        if self.protocol_version >= 16 {
            self.pack_u32(0); // sem prazo para o comando
        }
        if self.protocol_version >= 18 {
            self.pack_u32(0); // cursor comum, so para a frente
        }
        if self.protocol_version >= 19 {
            self.pack_u32(MAX_INLINE_BLOB as u32);
        }
    }

    pub fn op_execute2(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        output_blr: &[u8],
    ) -> Result<(), Error> {
        debug_print!("op_execute2()");

        // Pre-process blob parameters BEFORE building the execute packet
        let processed_params = self.preprocess_blob_params(params, trans_handle)?;

        self.pack_u32(OP_EXECUTE2);
        self.pack_u32(stmt_handle as u32);
        self.pack_u32(trans_handle as u32);

        if processed_params.len() == 0 {
            self.pack_u32(0);
            self.pack_u32(0);
            self.pack_u32(0);
        } else {
            let (values, blr) = self.params_to_blr(&processed_params)?;
            self.pack_bytes(&blr);
            self.pack_u32(0);
            self.pack_u32(1);
            self.append_bytes(&values);
        }
        self.pack_bytes(output_blr);
        self.pack_u32(0);
        self.pack_execute_extras();

        self.send_packets()?;
        Ok(())
    }

    pub fn op_exec_immediate(&mut self, trans_handle: i32, query: &str) -> Result<(), Error> {
        debug_print!("op_exec_immediate()");
        let desc_items: Vec<u8> = vec![];

        self.pack_u32(OP_EXEC_IMMEDIATE);
        self.pack_u32(trans_handle as u32);
        self.pack_u32(self.db_handle as u32);
        self.pack_u32(3); // dialect = 3
        self.pack_str(query);
        self.pack_bytes(&desc_items);
        self.pack_u32(BUFFER_LEN);
        self.send_packets()?;
        Ok(())
    }

    /// Pedido de `rows` linhas. `blr` vazio = o descritor do pedido anterior desta execucao.
    fn pack_fetch(&mut self, stmt_handle: i32, blr: &[u8], rows: u32) {
        self.pack_u32(OP_FETCH);
        self.pack_u32(stmt_handle as u32);
        self.pack_bytes(blr);
        self.pack_u32(0);
        self.pack_u32(rows);
    }

    pub fn op_fetch(&mut self, stmt_handle: i32, blr: &[u8], rows: u32) -> Result<(), Error> {
        self.pack_fetch(stmt_handle, blr, rows);
        self.send_packets()
    }

    /// Le um lote. Falha antes da primeira linha volta como `Err`; depois dela, em `Batch::error`.
    pub fn op_fetch_response(
        &mut self,
        trans_handle: i32,
        xsqlda: &[XSQLVar],
        inline_room: usize,
    ) -> Result<Batch, Error> {
        debug_print!("op_fetch_response()");
        let mut opcode = self.next_opcode()?;
        while opcode == OP_RESPONSE && self.lazy_response_count > 0 {
            self.lazy_response_count -= 1;
            // Limpeza lazy (fechar cursor/statement) que falhou: o quadro veio inteiro, o
            // fluxo segue alinhado e o erro dela nao e o desta leitura. Falha de I/O ou de
            // protocolo para tudo.
            if let Err(e) = self.parse_op_response()
                && (self.channel.is_failed() || !matches!(e, Error::FirebirdError(_)))
            {
                self.lazy_response_count = 0;
                return Err(e);
            }
            opcode = self.next_opcode()?;
        }

        if opcode != OP_FETCH_RESPONSE {
            if opcode != OP_RESPONSE {
                self.channel.mark_failed();
                return Err(protocol_error("opcode inesperado no inicio do fetch"));
            }
            self.parse_op_response()?;
            return Err(Error::FirebirdError(FirebirdError::new(
                "op fetch response error",
                0,
            )));
        }

        let mut batch = Batch::new(inline_room);
        match self.read_batch_rows(trans_handle, xsqlda, &mut batch) {
            Ok(more) => batch.more = more,
            Err(e) if batch.rows.is_empty() => return Err(e),
            Err(e) => batch.error = Some(e),
        }
        Ok(batch)
    }

    /// As linhas de um lote, a partir do cabecalho da primeira. Devolve se o cursor tem mais.
    fn read_batch_rows(&mut self, trans_handle: i32, xsqlda: &[XSQLVar], batch: &mut Batch) -> Result<bool, Error> {
        let mut status = self.read_u32()?;
        let mut count = self.read_u32()?;
        let mut nulls = Vec::new();
        while count > 0 {
            self.read_row(trans_handle, xsqlda, &mut nulls, batch)?;
            // Cada linha traz o proprio cabecalho: nunca descartar o opcode. Um op_response de
            // erro no meio do fetch (cursor abortado) era lido como "status 0, sem linhas" e
            // o resto do quadro corrompia o fluxo.
            match self.next_opcode()? {
                OP_FETCH_RESPONSE => {}
                OP_RESPONSE => {
                    self.parse_op_response()?;
                    // Resposta benigna no lugar do cabecalho da linha: dados truncados e fluxo
                    // fora do esperado; nunca sucesso silencioso.
                    self.channel.mark_failed();
                    return Err(protocol_error("op_response sem erro no meio das linhas"));
                }
                _ => {
                    self.channel.mark_failed();
                    return Err(protocol_error("opcode inesperado entre linhas do fetch"));
                }
            }
            status = self.read_u32()?;
            count = self.read_u32()?;
        }

        self.inline_blobs.clear();
        Ok(status != 100)
    }

    /// Execute + fetch no mesmo envio (1 ida e volta a menos). Se o execute falha, a resposta
    /// do fetch ja pedido ainda vem atras: e consumida (com prazo curto) para o fio nao ficar
    /// com resposta orfa; se nao der, o canal e inutilizado. O erro devolvido e o do execute.
    /// Com `Ok` o cursor esta aberto no servidor e as linhas pedidas sao lidas por
    /// `op_fetch_response`.
    pub fn execute_and_request_rows(
        &mut self,
        stmt_handle: i32,
        trans_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        blr: &[u8],
        rows: u32,
    ) -> Result<(), Error> {
        self.pack_execute(stmt_handle, trans_handle, params)?;
        self.op_fetch(stmt_handle, blr, rows)?;
        if let Err(e) = self.op_response() {
            if !self.channel.is_failed() && matches!(e, Error::FirebirdError(_)) {
                self.begin_cleanup();
                // Erro de SQL do fetch orfao e esperado e descartado; falha de I/O ja marcou o canal.
                let _ = self.op_response();
                self.end_cleanup();
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn op_detach(&mut self) -> Result<(), Error> {
        debug_print!("op_detatch()");
        self.pack_u32(OP_DETACH);
        self.pack_u32(self.db_handle as u32);
        self.send_packets()?;
        Ok(())
    }

    pub fn op_open_blob(&mut self, blob_id: &Vec<u8>, trans_handle: i32) -> Result<(), Error> {
        debug_print!("op_open_blob()");
        self.pack_u32(OP_OPEN_BLOB);
        self.pack_u32(trans_handle as u32);
        self.append_bytes(blob_id);
        self.send_packets()?;
        Ok(())
    }

    fn pack_open_blob2(&mut self, blob_id: &[u8], trans_handle: i32) {
        self.pack_u32(OP_OPEN_BLOB2);
        self.pack_u32(0);
        self.pack_u32(trans_handle as u32);
        self.append_bytes(blob_id);
    }

    pub fn op_create_blob2(&mut self, trans_handle: i32) -> Result<(), Error> {
        debug_print!("op_create_blob2()");
        self.pack_u32(OP_CREATE_BLOB2);
        self.pack_u32(0);
        self.pack_u32(trans_handle as u32);
        self.pack_u32(0);
        self.pack_u32(0);
        self.send_packets()?;
        Ok(())
    }

    fn pack_get_segments(&mut self, blob_handle: i32, times: usize) {
        for _ in 0..times {
            self.pack_u32(OP_GET_SEGMENT);
            self.pack_u32(blob_handle as u32);
            self.pack_u32(BLOB_READ_SIZE);
            self.pack_u32(0);
        }
    }

    fn pack_put_segment(&mut self, blob_handle: i32, segment: &[u8]) {
        self.pack_u32(OP_PUT_SEGMENT);
        self.pack_u32(blob_handle as u32);
        self.pack_u32(segment.len() as u32);
        self.pack_bytes(segment);
    }

    pub fn op_batch_segments(&mut self, blob_handle: i32, seg_data: &Vec<u8>) -> Result<(), Error> {
        debug_print!("op_batch_segments()");
        let ln = seg_data.len();
        self.pack_u32(OP_BATCH_SEGMENTS);
        self.pack_u32(blob_handle as u32);
        self.pack_u32(ln as u32);
        self.pack_u32(ln as u32);
        self.pack_bytes(&utils::int16_to_bytes(ln as u16));
        self.pack_bytes(seg_data);
        let pad_length: usize = (4 - (ln + 2) % 4) % 4;
        self.append_bytes(&vec![0; pad_length]);
        self.send_packets()?;

        Ok(())
    }

    fn pack_close_blob(&mut self, blob_handle: i32) {
        self.pack_u32(OP_CLOSE_BLOB);
        self.pack_u32(blob_handle as u32);
    }

    // ===== Event Operations =====

    /// Queue events for notification (POST_EVENT support)
    pub fn op_que_events(&mut self, event_buffer: &[u8]) -> Result<i32, Error> {
        debug_print!("op_que_events()");

        // Generate a unique event ID
        static EVENT_ID_COUNTER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(1);
        let event_id = EVENT_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        self.pack_u32(OP_QUE_EVENTS);
        self.pack_u32(self.db_handle as u32);
        self.pack_bytes(event_buffer);
        self.pack_u32(0); // ast (callback) - not used in wire protocol
        self.pack_u32(0); // arg - not used in wire protocol
        self.pack_u32(event_id as u32);
        self.send_packets()?;

        // Get response - the handle in response is the actual event_id assigned by server
        let (server_event_id, _, _) = self.op_response()?;
        Ok(server_event_id)
    }

    /// Cancel previously queued events
    pub fn op_cancel_events(&mut self, event_id: i32) -> Result<(), Error> {
        debug_print!("op_cancel_events()");
        self.pack_u32(OP_CANCEL_EVENTS);
        self.pack_u32(self.db_handle as u32);
        self.pack_u32(event_id as u32);
        self.send_packets()?;
        self.op_response()?;
        Ok(())
    }

    /// Wait for event notification with timeout
    /// Returns Some(result_buffer) if event fired, None if timeout
    pub fn wait_for_event(&mut self, timeout_ms: u32) -> Result<Option<Vec<u8>>, Error> {
        debug_print!("wait_for_event(timeout={})", timeout_ms);

        // Set socket read timeout
        self.channel.set_read_timeout(Some(std::time::Duration::from_millis(timeout_ms as u64)))?;

        // Try to receive opcode (timeout aqui e o fim normal da espera, nao falha do canal)
        self.channel.set_tolerate_timeout(true);
        let result = self.recv_packets(4);
        self.channel.set_tolerate_timeout(false);

        // Reset timeout to blocking
        self.channel.restore_read_timeout()?;

        match result {
            Ok(opcode_bytes) => {
                let mut opcode = utils::bytes_to_buint32(&opcode_bytes);
                while opcode == OP_DUMMY {
                    opcode = self.read_u32()?;
                }

                if opcode == OP_EVENT {
                    // Parse event response
                    let _db_handle = self.read_u32()?;
                    let buf_len = self.read_u32()?;
                    let result_buffer = self.recv_packets_alignment(buf_len as usize)?;
                    let _ast = self.read_u32()?;
                    let _arg = self.read_u32()?;
                    let _event_id = self.read_u32()?;
                    Ok(Some(result_buffer))
                } else if opcode == OP_RESPONSE {
                    // May be an error or other response
                    self.parse_op_response()?;
                    Ok(None)
                } else {
                    Err(Error::PoolError(format!(
                        "Unexpected opcode {} waiting for event",
                        opcode
                    )))
                }
            }
            Err(e) => {
                // Check if it's a timeout error
                if let Error::IoError(ref io_err) = e {
                    if io_err.kind() == std::io::ErrorKind::WouldBlock
                        || io_err.kind() == std::io::ErrorKind::TimedOut
                    {
                        return Ok(None); // Timeout, no event
                    }
                }
                Err(e)
            }
        }
    }

    /// Proximo opcode de resposta. Pula keepalives (`OP_DUMMY`) e guarda os BLOBs que vem junto da
    /// linha seguinte; se o que segue nao e linha, eles nao servem para mais nada.
    fn next_opcode(&mut self) -> Result<u32, Error> {
        loop {
            match self.read_u32()? {
                OP_DUMMY => {}
                OP_INLINE_BLOB => self.read_inline_blob()?,
                opcode => {
                    if opcode != OP_FETCH_RESPONSE && opcode != OP_SQL_RESPONSE {
                        self.inline_blobs.clear();
                    }
                    return Ok(opcode);
                }
            }
        }
    }

    fn read_inline_blob(&mut self) -> Result<(), Error> {
        let trans_handle = self.read_u32()? as i32;
        let mut id = [0; 8];
        id.copy_from_slice(self.channel.view(8)?);
        self.inline_blob_field(|_| true)?; // informacoes do BLOB: nao usadas
        let mut content = Vec::new();
        self.inline_blob_field(|raw| {
            content.reserve_exact(raw.len().saturating_sub(2));
            append_segments(raw, &mut content)
        })?;
        self.inline_blobs.store(trans_handle, id, content);
        Ok(())
    }

    /// Campo `[tamanho][dados][enchimento]` do BLOB em linha, conferido antes de ser usado: qualquer
    /// coisa fora do lugar quer dizer que o fio desalinhou.
    fn inline_blob_field(&mut self, accept: impl FnOnce(&[u8]) -> bool) -> Result<(), Error> {
        let length = self.read_u32()? as usize;
        let length = self.bounded(length, MAX_INLINE_BLOB)?;
        let (field, padding) = self.channel.view(length.next_multiple_of(4))?.split_at(length);
        if padding.iter().all(|b| *b == 0) && accept(field) {
            Ok(())
        } else {
            Err(self.describe_fail("BLOB em linha malformado"))
        }
    }

    pub fn op_response(&mut self) -> Result<(i32, Vec<u8>, Vec<u8>), Error> {
        self.op_response_with()
    }

    /// Resposta de commit/rollback (mesma regra de `op_response`: o erro de uma limpeza lazy
    /// pendente nunca faz a operacao atual parecer ter falhado; vale a resposta dela).
    pub fn op_response_end(&mut self) -> Result<(i32, Vec<u8>, Vec<u8>), Error> {
        self.op_response_with()
    }

    /// Le a resposta da operacao atual. Respostas de limpezas lazy pendentes (fechar cursor,
    /// soltar statement, fechar blob) vem antes no fio e sao consumidas; um erro SQL delas e
    /// descartado: a operacao atual JA executou no servidor (um DML, um begin) e o seu resultado
    /// vale, senao o chamador veria falha de uma gravacao que aconteceu ou perderia o handle de
    /// uma transacao que abriu.
    fn op_response_with(&mut self) -> Result<(i32, Vec<u8>, Vec<u8>), Error> {
        debug_print!("op_response()");
        let mut opcode = self.next_opcode()?;
        while opcode == OP_RESPONSE && self.lazy_response_count > 0 {
            self.lazy_response_count -= 1;
            if let Err(e) = self.parse_op_response() {
                // Quadro completo de erro SQL: o fluxo segue alinhado e a resposta propria
                // desta operacao ainda esta no fio; o erro da limpeza e descartado. Falha de
                // I/O ou de protocolo para tudo.
                if self.channel.is_failed() || !matches!(e, Error::FirebirdError(_)) {
                    self.lazy_response_count = 0;
                    return Err(e);
                }
            }
            opcode = self.next_opcode()?;
        }

        if opcode != OP_RESPONSE {
            self.channel.mark_failed();
            return Err(Error::FirebirdError(FirebirdError::new(
                "Authentication error",
                0,
            )));
        }
        self.parse_op_response()
    }

    #[cfg(test)]
    pub(crate) fn sends(&self) -> usize {
        self.channel.sends
    }

    /// Inutiliza o canal (quem detecta uma falha que o fio nao viu, ou testes).
    pub(crate) fn mark_channel_failed(&mut self) {
        self.channel.mark_failed();
    }

    /// O canal ja falhou: nada de enviar/ler limpeza (cada tentativa esperaria um prazo inteiro).
    pub(crate) fn channel_failed(&self) -> bool {
        self.channel.is_failed()
    }

    /// Prazo curto para operacoes de limpeza; volte com `end_cleanup`.
    pub(crate) fn begin_cleanup(&mut self) {
        self.channel.set_cleanup_timeout(CLEANUP_TIMEOUT);
    }

    pub(crate) fn end_cleanup(&mut self) {
        if !self.channel.is_failed() {
            self.channel.restore_timeouts();
        }
    }

    /// Uma linha no formato do fio: mapa de nulos (um bit por coluna, sem teto de colunas) e so os
    /// valores nao nulos. Cada valor e lido direto do buffer do canal. `nulls` e reaproveitado
    /// entre linhas. BLOB que veio junto entra pronto; o que nao veio fica anotado em `pending`.
    fn read_row(
        &mut self,
        trans_handle: i32,
        xsqlda: &[XSQLVar],
        nulls: &mut Vec<u8>,
        batch: &mut Batch,
    ) -> Result<(), Error> {
        nulls.clear();
        nulls.extend_from_slice(self.channel.view_aligned(xsqlda.len().div_ceil(8))?);
        let mut row = Vec::with_capacity(xsqlda.len());
        for (i, x) in xsqlda.iter().enumerate() {
            if nulls[i / 8] & (1u8 << (i % 8)) != 0 {
                row.push(CellValue::Null);
                continue;
            }
            if x.sqltype == SQL_TYPE_BLOB {
                let mut id = [0; 8];
                id.copy_from_slice(self.channel.view(8)?);
                let content = match self.inline_blobs.take(trans_handle, &id) {
                    Some(content) if content.len() <= batch.inline_room => {
                        batch.inline_room -= content.len();
                        content
                    }
                    _ => {
                        batch.pending.push((batch.rows.len(), i));
                        id.to_vec()
                    }
                };
                row.push(x.blob_cell(content));
                continue;
            }
            let length = match x.io_length() {
                // VARCHAR nunca passa do tamanho declarado no describe.
                n if n < 0 => {
                    let n = self.read_u32()? as usize;
                    self.bounded(n, x.sqllen as usize)?
                }
                n => n as usize,
            };
            match x.value(self.channel.view_aligned(length)?) {
                Ok(v) => row.push(v),
                Err(e) => {
                    // O resto da linha e das seguintes ficou no fio.
                    self.channel.mark_failed();
                    return Err(e.into());
                }
            }
        }
        self.inline_blobs.clear();
        batch.rows.push(row);
        Ok(())
    }

    /// Resposta de linha unica: nenhuma ou uma linha.
    fn op_sql_response(&mut self, trans_handle: i32, xsqlda: &[XSQLVar]) -> Result<Batch, Error> {
        debug_print!("op_sql_response()");
        let mut opcode = self.next_opcode()?;
        // Respostas lazy pendentes (fechar cursor/statement) chegam ANTES da linha, como no fetch.
        while opcode == OP_RESPONSE && self.lazy_response_count > 0 {
            self.lazy_response_count -= 1;
            if let Err(e) = self.parse_op_response()
                && (self.channel.is_failed() || !matches!(e, Error::FirebirdError(_)))
            {
                self.lazy_response_count = 0;
                return Err(e);
            }
            opcode = self.next_opcode()?;
        }
        if opcode == OP_RESPONSE {
            self.parse_op_response()?; // error
            // Resposta benigna no lugar da linha: o fluxo nao e o esperado.
            self.channel.mark_failed();
            return Err(protocol_error("op_response sem erro no lugar da linha"));
        }
        if opcode != OP_SQL_RESPONSE {
            self.channel.mark_failed();
            return Err(protocol_error("opcode inesperado no lugar da linha"));
        }

        let mut batch = Batch::new(usize::MAX);
        if self.read_u32()? == 0 {
            self.inline_blobs.clear();
        } else {
            self.read_row(trans_handle, xsqlda, &mut Vec::new(), &mut batch)?;
        }
        Ok(batch)
    }

    pub fn create_blob(&mut self, value: &[u8], trans_handle: i32) -> Result<Vec<u8>, Error> {
        // O buffer de saida suspenso volta SEMPRE, inclusive em erro.
        let saved = self.suspend_buffer();
        let result = self.write_blob(value, trans_handle);
        self.resume_buffer(saved);
        result
    }

    /// Grava em grupos de pedacos por envio, com o fechamento junto do ultimo. As respostas de um
    /// grupo sao todas lidas antes do seguinte. O id so e devolvido com o BLOB fechado.
    fn write_blob(&mut self, value: &[u8], trans_handle: i32) -> Result<Vec<u8>, Error> {
        self.op_create_blob2(trans_handle)?;
        let (blob_handle, blob_id, _) = self.op_response()?;
        let mut groups = value.chunks(BLOB_WRITE_GROUP).peekable();
        loop {
            let group = groups.next().unwrap_or_default(); // BLOB vazio: so o fechamento
            let last = groups.peek().is_none();
            let mut requests = 0;
            for segment in group.chunks(BLOB_SEGMENT_SIZE) {
                self.pack_put_segment(blob_handle, segment);
                requests += 1;
            }
            if last {
                self.pack_close_blob(blob_handle);
                requests += 1;
            }
            self.channel.ensure_write_timeout(SEND_TIMEOUT);
            let sent = self.send_packets();
            self.end_cleanup();
            sent?;
            if let Err(e) = self.read_responses(requests) {
                // O fechamento que ja foi (com erro ou nao) nao se repete.
                if !last {
                    self.cancel_blob(blob_handle);
                }
                return Err(e);
            }
            if last {
                return Ok(blob_id);
            }
        }
    }

    /// BLOB com os pedacos exatos do teste (inclusive vazios).
    #[cfg(test)]
    pub(crate) fn test_write_segments(&mut self, trans_handle: i32, segments: &[&[u8]]) -> Result<Vec<u8>, Error> {
        self.op_create_blob2(trans_handle)?;
        let (blob_handle, blob_id, _) = self.op_response()?;
        for segment in segments {
            self.pack_put_segment(blob_handle, segment);
        }
        self.pack_close_blob(blob_handle);
        self.send_packets()?;
        self.read_responses(segments.len() + 1)?;
        Ok(blob_id)
    }

    /// Descarta um BLOB que nao chegou a ser fechado.
    fn cancel_blob(&mut self, blob_handle: i32) {
        self.pack_u32(OP_CANCEL_BLOB);
        self.pack_u32(blob_handle as u32);
        if self.send_packets().is_ok() {
            self.skip_responses(1);
        }
    }

    /// Pre-process parameters to create blobs BEFORE building the execute packet.
    /// This avoids calling create_blob() while building the packet.
    fn preprocess_blob_params(
        &mut self,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        trans_handle: i32,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>, bool)>, Error> {
        let mut result = Vec::with_capacity(params.len());

        for p in params.iter() {
            // Check if this is a large blob marker (BLR[0] == 9)
            if p.1.len() >= 2 && p.1[0] == 9 && !p.2 {
                // Large blob: create it now and replace with blob_id
                let blob_id = self.create_blob(&p.0, trans_handle)?;
                // BLR 9 (blr_quad) with scale 0 for blob reference
                result.push((blob_id, vec![9, 0], false));
            } else {
                // Keep parameter as-is
                result.push((p.0.clone(), p.1.clone(), p.2));
            }
        }

        Ok(result)
    }

    fn params_to_blr(
        &mut self,
        params: &[(Vec<u8>, Vec<u8>, bool)],
    ) -> Result<(Vec<u8>, Vec<u8>), Error> {
        let mut values_list: Vec<u8> = Vec::new();
        let mut blr_list: Vec<u8> = Vec::new();
        let ln = params.len() * 2;
        let blr = vec![5, 2, 4, 0, (ln & 0xFF) as u8, ((ln >> 8) & 0xFF) as u8];
        blr_list.write(&blr)?;

        // Calculate null bitmap size (supports >128 columns)
        let mut n = params.len() / 8;
        if params.len() % 8 != 0 {
            n += 1;
        }
        if (n % 4) != 0 {
            // padding to 4-byte boundary
            n += 4 - n % 4;
        }

        // Build null bitmap using byte array (not u128) to support unlimited columns
        let mut null_bytes: Vec<u8> = vec![0u8; n];
        for (i, (_value, _blr, isnull)) in params.iter().enumerate() {
            if *isnull {
                let byte_index = i / 8;
                let bit_index = i % 8;
                if byte_index < null_bytes.len() {
                    null_bytes[byte_index] |= 1u8 << bit_index;
                }
            }
        }

        // Write null bitmap to values
        values_list.write(&null_bytes)?;

        for p in params.iter() {
            values_list.write(&p.0)?;
            blr_list.write(&p.1)?;
            blr_list.write(&[7, 0])?;
        }

        blr_list.write(&[255, 76])?;
        Ok((values_list, blr_list))
    }
}

impl Drop for WireProtocol {
    fn drop(&mut self) {
        // Canal que ja falhou: o socket fecha ao soltar, sem esperar resposta do servidor.
        if self.channel.is_failed() {
            return;
        }
        // Conexao saudavel: o detach tem prazo curto, nao o prazo cheio de socket.
        self.channel.set_cleanup_timeout(CLEANUP_TIMEOUT);
        // Silently ignore errors during cleanup - Drop implementations should never panic
        if let Ok(()) = self.op_detach() {
            let _ = self.op_response();
        }
    }
}

/// Testes do fluxo de fio contra um servidor falso em loopback: sem Firebird, bytes exatos.
#[cfg(test)]
pub(crate) mod fluxo_de_fio {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    pub(crate) fn u32b(n: u32) -> Vec<u8> {
        n.to_be_bytes().to_vec()
    }
    pub(crate) fn xdr(b: &[u8]) -> Vec<u8> {
        let mut v = u32b(b.len() as u32);
        v.extend_from_slice(b);
        v.extend(std::iter::repeat_n(0u8, (4 - b.len() % 4) % 4));
        v
    }
    /// op_response: opcode, handle, oid(8), buffer vazio e o status vector dado.
    pub(crate) fn response(handle: u32, status: &[u8]) -> Vec<u8> {
        let mut v = u32b(OP_RESPONSE);
        v.extend(u32b(handle));
        v.extend([0u8; 8]);
        v.extend(xdr(b""));
        v.extend_from_slice(status);
        v.extend(u32b(ISC_ARG_END));
        v
    }
    pub(crate) fn gds_error() -> Vec<u8> {
        let mut v = u32b(ISC_ARG_GDS);
        v.extend(u32b(335544321));
        v
    }

    /// O codigo SQL e negativo: na mensagem saia como 4294967092 em vez de -204.
    #[test]
    fn a_negative_number_in_the_error_message_keeps_its_sign() {
        let status = [ISC_ARG_GDS, 335544436, ISC_ARG_NUMBER, -204i32 as u32].map(u32b).concat();
        let mut wp = wire(response(0, &status), 5);
        let Err(Error::FirebirdError(e)) = wp.op_response() else { panic!("era para dar erro") };
        assert_eq!(e.sql_code, -204);
        assert!(e.message.contains("-204"), "{}", e.message);
    }

    /// O texto de um argumento nao e modelo: `@2` dentro dele fica como veio, e os argumentos do
    /// segundo erro nao entram na mensagem do primeiro.
    #[test]
    fn an_argument_is_never_read_as_part_of_the_message_template() {
        let text = |s: &str| [u32b(ISC_ARG_STRING), xdr(s.as_bytes())].concat();
        let unique = [u32b(ISC_ARG_GDS), u32b(335544665)].concat();
        let status = [unique.clone(), text("PK_@2_@1"), text("T"), unique, text("OUTRA"), text("U")].concat();
        let mut wp = wire(response(0, &status), 5);
        let Err(Error::FirebirdError(e)) = wp.op_response() else { panic!("era para dar erro") };
        let line = |key: &str, table: &str| {
            format!("violation of PRIMARY or UNIQUE KEY constraint \"{key}\" on table \"{table}\"\n")
        };
        assert_eq!(e.message, line("PK_@2_@1", "T") + &line("OUTRA", "U"));
    }

    /// WireProtocol ligado a um servidor que escreve `bytes`, fica calado e desliga quando o
    /// cliente se despede (op_detach).
    pub(crate) fn wire(bytes: Vec<u8>, socket_timeout: u64) -> WireProtocol {
        wire_to(bytes, socket_timeout, |stream| {
            let goodbye = u32b(OP_DETACH);
            let mut buf = [0u8; 4096];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 || (n >= 8 && buf[n - 8..n - 4] == goodbye[..]) {
                    return;
                }
            }
        })
    }

    /// Como `wire`, mas o servidor nunca reage a nada (rede meio aberta).
    pub(crate) fn mute_wire(bytes: Vec<u8>, socket_timeout: u64) -> WireProtocol {
        wire_to(bytes, socket_timeout, |_| thread::sleep(Duration::from_secs(8)))
    }

    fn wire_to(
        bytes: Vec<u8>,
        socket_timeout: u64,
        afterwards: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
    ) -> WireProtocol {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(&bytes);
                afterwards(&mut stream);
            }
        });
        let params = ConnParams {
            host: "127.0.0.1".into(),
            port,
            username: "u".into(),
            password: "p".into(),
            db_name: "db".into(),
        };
        let mut options = HashMap::new();
        options.insert("timezone".to_owned(), String::new());
        options.insert("socket_timeout".to_owned(), socket_timeout.to_string());
        WireProtocol::new(&params, &options).unwrap()
    }

    pub(crate) fn allocate_request() -> Vec<u8> {
        [u32b(OP_ALLOCATE_STATEMENT), u32b(0)].concat()
    }
    pub(crate) fn prepare_request(stmt: i32, trans: i32, sql: &str) -> Vec<u8> {
        let mut items = vec![ISC_INFO_SQL_STMT_TYPE];
        items.extend(info_sql_select_describe_vars());
        [
            u32b(OP_PREPARE_STATEMENT),
            u32b(trans as u32),
            u32b(stmt as u32),
            u32b(3),
            xdr(sql.as_bytes()),
            xdr(&items),
            u32b(BUFFER_LEN),
        ]
        .concat()
    }

    /// Aceite do servidor (op_cond_accept, Srp, sem dados de autenticacao).
    fn accept_frame(accept_type: u32) -> Vec<u8> {
        let mut v = u32b(OP_COND_ACCEPT);
        v.extend([0xff, 0xff, 0x80, 17]);
        v.extend(u32b(1));
        v.extend(u32b(accept_type));
        v.extend(xdr(b"")); // dados de autenticacao
        v.extend(xdr(b"Srp"));
        v.extend(u32b(0)); // ainda nao autenticado
        v.extend(xdr(b"chaves")); // "skip keys", com enchimento
        v
    }

    /// O servidor manda o aceite INTEIRO sem compressao e so depois liga (`server.cpp`,
    /// `port->send(send); port_flags |= PORT_compressed`). Entregue um byte por vez, o aceite tem
    /// de ser lido como veio; a partir da resposta seguinte, comprimida.
    #[test]
    fn compression_starts_only_after_the_whole_accept_frame() {
        use crate::compression::WireCompressor;
        use crate::fake_server::{FakeServer, Step};
        let refusal = response(0, &gds_error());
        let mut compressed = Vec::new();
        WireCompressor::new().compress_into(&refusal, &mut compressed).unwrap();
        for (compress, accept_type, reply) in [
            ("true", PTYPE_LAZY_SEND | PFLAG_COMPRESS, compressed),
            ("false", PTYPE_LAZY_SEND, refusal.clone()),
            ("true", PTYPE_LAZY_SEND, refusal), // servidor que nao aceitou comprimir
        ] {
            let server = FakeServer::new(vec![
                Step::SendByteByByte(accept_frame(accept_type)),
                Step::Skip, // op_cont_auth
                Step::Send(reply),
            ]);
            let mut wp = server.wire();
            let mut options = HashMap::new();
            options.insert("compress".to_owned(), compress.to_owned());
            let one = BigInt::from(1);
            let result = wp.parse_connect_response("u", "p", &options, &one, &one);
            match result {
                Err(Error::FirebirdError(e)) => assert!(e.message.contains("arithmetic"), "{}", e.message),
                other => panic!("compress={compress}: esperava a recusa do servidor, veio {other:?}"),
            }
            wp.mark_channel_failed(); // nada de detach comprimido no fim do roteiro
            drop(wp);
            server.verify();
        }
    }

    #[test]
    fn warning_and_os_error_tags_are_consumed_so_the_next_frame_stays_aligned() {
        // Aviso puro (isc_arg_warning + codigo + argumento) NAO e erro e nao deixa bytes.
        let mut warning = u32b(ISC_ARG_WARNING);
        warning.extend(u32b(335544322));
        warning.extend(u32b(ISC_ARG_STRING));
        warning.extend(xdr(b"abc"));
        let mut bytes = response(5, &warning);
        // Erro com codigo do sistema (win32) no meio: continua sendo erro, e alinhado.
        let mut with_os = gds_error();
        with_os.extend(u32b(ISC_ARG_WIN32));
        with_os.extend(u32b(10054));
        bytes.extend(response(6, &with_os));
        bytes.extend(response(7, &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.op_response().unwrap().0, 5);
        assert!(matches!(wp.op_response(), Err(Error::FirebirdError(_))));
        assert_eq!(wp.op_response().unwrap().0, 7, "fluxo desalinhado");
        assert!(!wp.channel_failed());
    }

    #[test]
    fn unknown_status_tag_is_a_protocol_error_and_marks_the_channel() {
        let mut wp = wire(response(1, &u32b(9999)), 3);
        let error = wp.op_response().unwrap_err();
        assert!(matches!(error, Error::FirebirdError(ref e) if e.message.contains("status vector")));
        assert!(wp.channel_failed());
    }

    #[test]
    fn an_error_between_fetch_rows_is_an_error_not_a_truncated_success() {
        // Cabecalho da 1a linha (status 0, 1 linha, sem colunas) e depois, no lugar do
        // cabecalho da 2a, um op_response de erro (cursor abortado).
        let mut bytes = u32b(OP_FETCH_RESPONSE);
        bytes.extend(u32b(0));
        bytes.extend(u32b(1));
        bytes.extend(response(0, &gds_error()));
        let mut wp = wire(bytes, 3);
        assert!(matches!(
            wp.op_fetch_response(1, &[], usize::MAX).and_then(Batch::complete),
            Err(Error::FirebirdError(_))
        ));
    }

    #[test]
    fn keepalive_between_fetch_rows_is_skipped() {
        let mut bytes = u32b(OP_FETCH_RESPONSE);
        bytes.extend(u32b(0));
        bytes.extend(u32b(1));
        bytes.extend(u32b(OP_DUMMY));
        bytes.extend(u32b(OP_FETCH_RESPONSE));
        bytes.extend(u32b(100)); // fim do cursor
        bytes.extend(u32b(0));
        let mut wp = wire(bytes, 3);
        let Batch { rows, more, .. } = wp.op_fetch_response(1, &[], usize::MAX).and_then(Batch::complete).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!more);
    }

    #[test]
    fn lazy_drain_skips_keepalive_and_a_lazy_error_never_hides_the_commit_response() {
        let build = || {
            let mut bytes = response(0, &gds_error()); // limpeza lazy 1: erro SQL
            bytes.extend(u32b(OP_DUMMY)); // keepalive no meio
            bytes.extend(response(0, &[])); // limpeza lazy 2: ok
            bytes.extend(response(42, &[])); // a resposta do proprio commit
            bytes.extend(response(43, &[])); // o que vem depois
            bytes
        };
        // Commit/rollback: o erro da limpeza nao o derruba; a resposta dele e a lida.
        let mut wp = wire(build(), 3);
        wp.lazy_response_count = 2;
        assert_eq!(wp.op_response_end().unwrap().0, 42);
        assert_eq!(wp.lazy_response_count, 0);
        assert_eq!(wp.op_response().unwrap().0, 43, "fluxo alinhado");
        // Operacao comum: o erro da limpeza tambem nao a derruba (o DML ja executou no servidor).
        let mut wp = wire(build(), 3);
        wp.lazy_response_count = 2;
        assert_eq!(wp.op_response().unwrap().0, 42);
        assert_eq!(wp.op_response().unwrap().0, 43, "fluxo alinhado");
    }

    #[test]
    fn a_lazy_cleanup_error_never_fails_the_dml_the_fetch_or_the_begin_that_followed_it() {
        // DML: o erro da limpeza pendente nao vira falha de uma gravacao que aconteceu
        let mut bytes = response(0, &gds_error());
        bytes.extend(response(0, &[])); // execute
        bytes.extend(response_buf(0, &records_buf(0, 0, 0, 3), &[])); // contagem
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        wp.lazy_response_count = 1;
        let n = wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_INSERT).unwrap();
        assert_eq!(n, Some(3));
        assert_eq!(wp.op_response().unwrap().0, 9, "fio desalinhado");
        // execute + fetch: o SELECT teve sucesso e a linha de fim do cursor e lida, sem invalidar
        let mut bytes = response(0, &gds_error());
        bytes.extend(response(0, &[])); // execute
        bytes.extend(u32b(OP_FETCH_RESPONSE));
        bytes.extend(u32b(100)); // fim do cursor
        bytes.extend(u32b(0));
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        wp.lazy_response_count = 1;
        wp.execute_and_request_rows(1, 1, &[], &[], 400).unwrap();
        let Batch { rows, more, .. } = wp.op_fetch_response(1, &[], usize::MAX).and_then(Batch::complete).unwrap();
        assert!(rows.is_empty() && !more);
        assert!(!wp.channel_failed());
        assert_eq!(wp.op_response().unwrap().0, 9, "fio desalinhado");
    }

    #[test]
    fn failed_channel_is_dropped_at_once_and_a_healthy_one_has_a_short_cleanup_deadline() {
        // Servidor mudo e prazo de socket de 1 s: a leitura falha e o canal fica marcado.
        let mut wp = mute_wire(Vec::new(), 1);
        assert!(wp.op_response().is_err());
        assert!(wp.channel_failed());
        let started = Instant::now();
        drop(wp);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "drop de canal falho nao espera: {:?}",
            started.elapsed()
        );
        // Canal saudavel com prazo de socket de 30 s: o detach espera so o prazo de limpeza.
        let wp = mute_wire(Vec::new(), 30);
        let started = Instant::now();
        drop(wp);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "detach usou o prazo cheio: {:?}",
            started.elapsed()
        );
    }

    // ---- handshake contra servidor falso que fala mais de uma vez
    fn handshake_server(second_reply: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                // op_accept_data, plugin Srp, sem dados: o cliente tem de mandar op_cont_auth.
                let mut accept = u32b(94);
                accept.extend([0, 0, 0, 17]);
                accept.extend(u32b(1));
                accept.extend(u32b(5));
                accept.extend(u32b(0));
                accept.extend(xdr(b"Srp"));
                accept.extend(u32b(0));
                accept.extend(u32b(0));
                let _ = stream.write_all(&accept);
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(&second_reply);
                thread::sleep(Duration::from_secs(2));
            }
        });
        port
    }

    fn connect_to(port: u16) -> Result<crate::Connection, Error> {
        crate::Connection::connect(&format!(
            "firebird://u:p@127.0.0.1:{port}/db?socket_timeout=3&auth_plugin_name=Srp"
        ))
    }

    #[test]
    fn empty_auth_data_after_cont_auth_is_an_error_not_a_panic() {
        // op_cont_auth com dados vazios (antes: slice fora dos limites).
        let mut reply = u32b(OP_CONT_AUTH);
        reply.extend(xdr(b""));
        reply.extend(xdr(b"Srp"));
        reply.extend(xdr(b""));
        reply.extend(xdr(b""));
        let port = handshake_server(reply);
        match connect_to(port) {
            Err(Error::FirebirdError(e)) => assert!(e.message.contains("autenticacao")),
            other => panic!("esperava erro de autenticacao: {:?}", other.err()),
        }
    }

    #[test]
    fn server_refusal_after_cont_auth_surfaces_its_error() {
        // Usuario inexistente: o servidor responde op_response de erro no lugar do op_cont_auth.
        let port = handshake_server(response(0, &gds_error()));
        assert!(matches!(
            connect_to(port),
            Err(Error::FirebirdError(ref e)) if e.message.contains("arithmetic")
        ));
    }

    #[test]
    fn truncated_auth_data_and_zero_server_key_are_errors() {
        // dados dizem sal de 200 bytes mas so ha 3
        let mut data = vec![0u8, 200, b'a', b'b', b'c'];
        let mut reply = u32b(OP_CONT_AUTH);
        reply.extend(xdr(&data));
        reply.extend(xdr(b"Srp"));
        reply.extend(xdr(b""));
        reply.extend(xdr(b""));
        assert!(matches!(
            connect_to(handshake_server(reply)),
            Err(Error::FirebirdError(ref e)) if e.message.contains("truncados")
        ));
        // sal vazio e B = 0
        data = vec![0u8, 0, 0, 1, b'0'];
        let mut reply = u32b(OP_CONT_AUTH);
        reply.extend(xdr(&data));
        reply.extend(xdr(b"Srp"));
        reply.extend(xdr(b""));
        reply.extend(xdr(b""));
        assert!(matches!(
            connect_to(handshake_server(reply)),
            Err(Error::FirebirdError(ref e)) if e.message.contains("chave publica")
        ));
    }

    // ===================== grupo A: canal morto, limites, describe, BLOB, fetch orfao =====================

    pub(crate) fn response_buf(handle: u32, buf: &[u8], status: &[u8]) -> Vec<u8> {
        let mut v = u32b(OP_RESPONSE);
        v.extend(u32b(handle));
        v.extend([0u8; 8]);
        v.extend(xdr(buf));
        v.extend_from_slice(status);
        v.extend(u32b(ISC_ARG_END));
        v
    }

    #[test]
    fn a_dead_channel_refuses_every_operation_before_sending() {
        let mut wp = wire(Vec::new(), 1);
        assert!(wp.op_response().is_err());
        assert!(wp.channel_failed());
        // Nenhuma operacao publica tenta falar com o canal depois da falha.
        for result in [wp.op_detach(), wp.op_commit(1), wp.op_rollback(1)] {
            match result {
                Err(Error::IoError(e)) => assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe),
                other => panic!("esperava BrokenPipe: {:?}", other.err()),
            }
        }
        assert!(wp.write_buf.is_empty(), "buffer de saida limpo");
    }

    #[test]
    fn a_failed_execute_does_not_leave_the_fetch_response_on_the_wire() {
        // execute com erro SQL, a resposta do fetch pedido junto (tambem erro) e a seguinte.
        let mut bytes = response(0, &gds_error());
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        let result = wp.execute_and_request_rows(1, 1, &[], &[], 400);
        assert!(matches!(result, Err(Error::FirebirdError(_))));
        assert_eq!(wp.op_response().unwrap().0, 9, "resposta orfa do fetch ficou no fio");
        assert!(!wp.channel_failed());
    }

    #[test]
    fn an_orphan_fetch_response_that_never_comes_invalidates_the_channel() {
        // So o erro do execute; a resposta do fetch nao chega: prazo curto e canal inutilizado.
        let mut wp = wire(response(0, &gds_error()), 30);
        let started = Instant::now();
        assert!(wp.execute_and_request_rows(1, 1, &[], &[], 400).is_err());
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert!(wp.channel_failed());
    }

    #[test]
    fn wire_lengths_above_the_cap_are_refused_before_reading() {
        // tamanho de texto do status vector
        let mut status = u32b(ISC_ARG_STRING);
        status.extend(u32b(0x7fff_ffff));
        let mut wp = wire(response(0, &status), 3);
        let started = Instant::now();
        assert!(matches!(wp.op_response(), Err(Error::FirebirdError(ref e)) if e.message.contains("limite")));
        assert!(wp.channel_failed());
        assert!(started.elapsed() < Duration::from_secs(2));
        // tamanho do buffer do op_response
        let mut bytes = u32b(OP_RESPONSE);
        bytes.extend(u32b(0));
        bytes.extend([0u8; 8]);
        bytes.extend(u32b(0xffff_ffff));
        let mut wp = wire(bytes, 3);
        assert!(matches!(wp.op_response(), Err(Error::FirebirdError(ref e)) if e.message.contains("limite")));
        assert!(wp.channel_failed());
    }

    /// Linha com mais de 8 colunas, nulos em posicoes variadas e enchimento, entregue um byte por
    /// vez, seguida de outra linha: tudo no lugar certo.
    #[test]
    fn rows_split_at_every_byte_are_read_in_place() {
        use crate::fake_server::{FakeServer, Step};
        let types = [
            (SQL_TYPE_VARYING, 5), (SQL_TYPE_TEXT, 3), (SQL_TYPE_LONG, 4), (SQL_TYPE_BOOLEAN, 1),
            (SQL_TYPE_INT64, 8), (SQL_TYPE_VARYING, 5), (SQL_TYPE_BLOB, 8), (SQL_TYPE_DOUBLE, 8),
            (SQL_TYPE_SHORT, 2), (SQL_TYPE_VARYING, 5),
        ];
        let columns: Vec<XSQLVar> = types
            .iter()
            .map(|(sqltype, sqllen)| {
                let mut x = varying_column(*sqllen);
                x.sqltype = *sqltype;
                x
            })
            .collect();
        let row = |nulls: [u8; 2]| {
            let values = [
                xdr(b"abcde"), b"xy \0".to_vec(), u32b(7), vec![1, 0, 0, 0],
                9i64.to_be_bytes().to_vec(), xdr(b""), vec![8; 8], 1.5f64.to_be_bytes().to_vec(),
                u32b(3), xdr(b"z"),
            ];
            let mut v = u32b(OP_FETCH_RESPONSE);
            v.extend(u32b(0));
            v.extend(u32b(1));
            v.extend([nulls[0], nulls[1], 0, 0]);
            for (i, value) in values.iter().enumerate() {
                if nulls[i / 8] & (1 << (i % 8)) == 0 {
                    v.extend(value);
                }
            }
            v
        };
        let mut bytes = row([0, 0]);
        bytes.extend(row([0b0100_0101, 0b10]));
        bytes.extend(u32b(OP_FETCH_RESPONSE));
        bytes.extend(u32b(100));
        bytes.extend(u32b(0));
        let server = FakeServer::new(vec![Step::SendByteByByte(bytes)]);
        let mut wp = server.wire();
        let Batch { rows, more, .. } = wp.op_fetch_response(1, &columns, usize::MAX).and_then(Batch::complete).unwrap();
        assert!(!more);
        let full = [
            CellValue::Varying("abcde".into()), CellValue::Text("xy".into()), CellValue::Long(7),
            CellValue::Boolean(true), CellValue::Int64(9), CellValue::Varying(String::new()),
            CellValue::BlobBinary(vec![8; 8]), CellValue::Double(1.5), CellValue::Short(3),
            CellValue::Varying("z".into()),
        ];
        assert_eq!(rows[0], full);
        for (i, cell) in rows[1].iter().enumerate() {
            let expected = if [0, 2, 6, 9].contains(&i) { &CellValue::Null } else { &full[i] };
            assert_eq!(cell, expected, "coluna {i}");
        }
        drop(wp);
        server.verify();
    }

    #[test]
    fn packets_are_padded_by_the_value_size_and_the_output_buffer_shrinks_back() {
        // O servidor le tudo: 3 MB nao cabem nos buffers do sistema (em Linux o envio ficaria parado).
        let mut wp = wire_to(vec![], 3, |stream| {
            let _ = std::io::copy(stream, &mut std::io::sink());
        });
        for start in 0..4 {
            for n in 0..10 {
                let value = vec![9u8; n];
                wp.write_buf = vec![7; start];
                wp.pack_bytes(&value);
                assert_eq!(wp.write_buf[start..], utils::xdr_bytes(&value), "{start} {n}");
            }
        }
        wp.write_buf = vec![0; 3 << 20];
        wp.send_packets().unwrap();
        assert!(wp.write_buf.capacity() <= WRITE_BUFFER_KEEP);
    }

    fn varying_column(sqllen: i32) -> XSQLVar {
        let mut x = XSQLVar::new();
        x.sqltype = SQL_TYPE_VARYING;
        x.sqllen = sqllen;
        x
    }

    #[test]
    fn a_varchar_longer_than_its_declared_size_is_refused() {
        let mut bytes = u32b(OP_FETCH_RESPONSE);
        bytes.extend(u32b(0));
        bytes.extend(u32b(1));
        bytes.extend([0u8; 4]); // bitmap de NULL (1 coluna, alinhado)
        bytes.extend(u32b(100)); // tamanho > sqllen 5
        let mut wp = wire(bytes, 3);
        let columns = [varying_column(5)];
        assert!(matches!(
            wp.op_fetch_response(1, &columns, usize::MAX).and_then(Batch::complete),
            Err(Error::FirebirdError(ref e)) if e.message.contains("limite")
        ));
        assert!(wp.channel_failed());
    }

    #[test]
    fn a_conversion_error_in_the_middle_of_a_fetch_invalidates_the_channel() {
        // Coluna ARRAY: o driver nao converte; o resto do quadro ficaria no fio.
        let mut column = XSQLVar::new();
        column.sqltype = SQL_TYPE_ARRAY;
        column.sqllen = 8;
        let mut bytes = u32b(OP_FETCH_RESPONSE);
        bytes.extend(u32b(0));
        bytes.extend(u32b(1));
        bytes.extend([0u8; 4]);
        bytes.extend([0u8; 8]);
        let mut wp = wire(bytes, 3);
        assert!(matches!(
            wp.op_fetch_response(1, &[column], usize::MAX).and_then(Batch::complete),
            Err(Error::ValueError(_))
        ));
        assert!(wp.channel_failed());
    }

    // ---- describe (pure) -------------------------------------------------
    fn item(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend((value.len() as u16).to_le_bytes());
        v.extend_from_slice(value);
        v
    }
    fn uint(n: u32) -> Vec<u8> {
        n.to_le_bytes().to_vec()
    }
    fn describe(columns: u32, items: &[Vec<u8>]) -> Vec<u8> {
        let mut v = item(ISC_INFO_SQL_STMT_TYPE, &uint(1));
        v.push(ISC_INFO_SQL_SELECT);
        v.push(ISC_INFO_SQL_DESCRIBE_VARS);
        v.extend((4u16).to_le_bytes());
        v.extend(uint(columns));
        for i in items {
            v.extend_from_slice(i);
        }
        v
    }

    #[test]
    fn describe_parses_a_well_formed_buffer() {
        let buf = describe(
            1,
            &[
                item(ISC_INFO_SQL_SQLDA_SEQ, &uint(1)),
                item(ISC_INFO_SQL_TYPE, &uint(449)), // VARYING com bit de nulo
                item(ISC_INFO_SQL_LENGTH, &uint(10)),
                item(ISC_INFO_SQL_ALIAS, b"NOME"),
                vec![ISC_INFO_SQL_DESCRIBE_END],
                vec![ISC_INFO_END],
            ],
        );
        let (stmt_type, columns, next) = parse_describe_first(&buf).unwrap();
        assert_eq!((stmt_type, next), (1, -1));
        assert_eq!(columns.len(), 1);
        assert_eq!(columns[0].sqltype, SQL_TYPE_VARYING);
        assert_eq!((columns[0].sqllen, columns[0].aliasname.as_str()), (10, "NOME"));
        assert!(validate_columns(&columns).is_ok());
    }

    #[test]
    fn describe_truncation_asks_for_the_rest_and_bad_buffers_are_errors_not_panics() {
        // truncado: pede continuacao a partir do indice 1
        let truncated = describe(
            2,
            &[
                item(ISC_INFO_SQL_SQLDA_SEQ, &uint(1)),
                item(ISC_INFO_SQL_TYPE, &uint(496)),
                vec![ISC_INFO_TRUNCATED],
            ],
        );
        assert_eq!(parse_describe_first(&truncated).unwrap().2, 1);
        // buffer curto em varios pontos
        let good = describe(
            1,
            &[
                item(ISC_INFO_SQL_SQLDA_SEQ, &uint(1)),
                item(ISC_INFO_SQL_TYPE, &uint(496)),
                vec![ISC_INFO_END],
            ],
        );
        for cut in 0..good.len() - 1 {
            // nenhum corte pode dar panic; a maioria e erro
            let _ = parse_describe_first(&good[..cut]);
        }
        // indice 0 (item de coluna antes do SQLDA_SEQ), indice alem das colunas, tag desconhecida
        for bad in [
            describe(1, &[item(ISC_INFO_SQL_TYPE, &uint(496)), vec![ISC_INFO_END]]),
            describe(
                1,
                &[
                    item(ISC_INFO_SQL_SQLDA_SEQ, &uint(5)),
                    item(ISC_INFO_SQL_TYPE, &uint(496)),
                    vec![ISC_INFO_END],
                ],
            ),
            describe(1, &[vec![200], vec![ISC_INFO_END]]),
            describe(40000, &[vec![ISC_INFO_END]]),
        ] {
            assert!(parse_describe_first(&bad).is_err());
        }
        // valor com tamanho absurdo
        assert!(parse_describe_first(&describe(1, &[item(ISC_INFO_SQL_SQLDA_SEQ, &[1; 9])])).is_err());
    }

    #[test]
    fn describe_columns_with_unknown_type_or_huge_length_are_refused_and_invalidate_the_channel() {
        let mut bad_type = XSQLVar::new();
        bad_type.sqltype = 9999;
        assert!(validate_columns(&[bad_type]).is_err());
        let mut huge = varying_column(70000);
        assert!(validate_columns(&[huge]).is_err());
        huge = varying_column(-1);
        assert!(validate_columns(&[huge]).is_err());
        assert!(validate_columns(&[varying_column(65535)]).is_ok());
        // parse_xsqlda marca o canal quando o describe e malformado
        let mut wp = wire(Vec::new(), 3);
        assert!(wp.parse_xsqlda(&[ISC_INFO_SQL_STMT_TYPE, 4], 1).is_err());
        assert!(wp.channel_failed());
    }

    // ---- BLOB --------------------------------------------------------------
    #[test]
    fn blob_error_closes_the_handle_and_restores_the_suspended_buffer() {
        // open ok (handle 3); get_segment devolve erro SQL; o close_blob de limpeza e respondido;
        // por fim uma resposta que prova o alinhamento.
        let mut bytes = response(3, &[]);
        bytes.extend(response(0, &gds_error()));
        bytes.extend(join(&vec![response(0, &gds_error()); 3])); // o resto do grupo
        bytes.extend(response(0, &[])); // resposta do op_close_blob de limpeza
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        wp.write_buf = vec![1, 2, 3];
        let result = wp.get_blob_segments(&vec![0u8; 8], 1);
        assert!(matches!(result, Err(Error::FirebirdError(_))));
        assert_eq!(wp.write_buf, vec![1, 2, 3], "buffer suspenso restaurado");
        assert_eq!(wp.op_response().unwrap().0, 9, "close_blob nao foi consumido");
    }

    #[test]
    fn malformed_blob_segment_and_no_progress_loop_are_errors() {
        // segmento declara 200 bytes e traz 1
        let mut bytes = response(3, &[]);
        bytes.extend(response_buf(0, &[200, 0, b'a'], &[]));
        let mut wp = wire(bytes, 3);
        assert!(matches!(
            wp.get_blob_segments(&vec![0u8; 8], 1),
            Err(Error::FirebirdError(ref e)) if e.message.contains("truncado")
        ));
        // servidor que responde sempre "mais" sem dados: nao prende o laco
        let mut bytes = response(3, &[]);
        for _ in 0..40 {
            bytes.extend(response(0, &[]));
        }
        let mut wp = wire(bytes, 3);
        assert!(matches!(
            wp.get_blob_segments(&vec![0u8; 8], 1),
            Err(Error::FirebirdError(ref e)) if e.message.contains("progresso")
        ));
    }

    /// Acima do teto por linha o BLOB nao e guardado: a celula fica para ser lida do servidor.
    #[test]
    fn inline_blobs_of_one_row_have_a_memory_limit_that_counts_empty_ones() {
        for size in [0, MAX_INLINE_BLOB] {
            let mut blobs = InlineBlobs::default();
            let fits = InlineBlobs::LIMIT / (size + InlineBlobs::ENTRY_COST);
            for i in 0..=fits as u64 {
                blobs.store(1, i.to_be_bytes(), vec![0; size]);
            }
            let kept = |blobs: &mut InlineBlobs, i: usize| blobs.take(1, &(i as u64).to_be_bytes()).is_some();
            assert!(!kept(&mut blobs, fits), "{size}");
            assert!(kept(&mut blobs, fits - 1), "{size}");
            blobs.clear();
            blobs.store(1, [9; 8], vec![0; size]);
            assert!(blobs.take(2, &[9; 8]).is_none(), "outra transacao");
            assert!(blobs.take(1, &[9; 8]).is_some(), "espaco devolvido");
        }
    }

    #[test]
    fn well_formed_blob_is_read_whole() {
        let mut bytes = response(3, &[]);
        bytes.extend(response_buf(1, &[3, 0, b'a', b'b', b'c', 2, 0, b'd', b'e'], &[]));
        bytes.extend(response_buf(2, &[1, 0, b'f'], &[])); // 2 = fim
        bytes.extend(join(&vec![response(2, &[]); 2])); // pedidos do grupo depois do fim
        bytes.extend(response(0, &[])); // close
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.get_blob_segments(&vec![0u8; 8], 1).unwrap(), b"abcdef");
        assert_eq!(wp.op_response().unwrap().0, 9);
    }


    // ===================== grupo C: contagem de linhas, TPB, cursor, singleton =====================

    fn records_buf(update: u32, delete: u32, select: u32, insert: u32) -> Vec<u8> {
        // ordem real do Firebird: update, delete, select, insert
        let mut body = Vec::new();
        for (id, v) in [(15u8, update), (16, delete), (13, select), (14, insert)] {
            body.push(id);
            body.extend(4u16.to_le_bytes());
            body.extend(v.to_le_bytes());
        }
        body.push(ISC_INFO_END);
        let mut buf = vec![ISC_INFO_SQL_RECORDS];
        buf.extend((body.len() as u16).to_le_bytes());
        buf.extend(body);
        buf.push(ISC_INFO_END);
        buf
    }

    #[test]
    fn records_are_read_by_item_id_with_validation() {
        let c = parse_records(&records_buf(1, 2, 30, 4)).unwrap();
        assert_eq!((c.update, c.delete, c.select, c.insert), (1, 2, 30, 4));
        assert_eq!(c.dml(), 7);
        // ordem diferente da do Firebird: pelo id, nao pela posicao
        let mut other = vec![ISC_INFO_SQL_RECORDS, 9, 0, 14, 4, 0, 5, 0, 0, 0];
        other.extend([ISC_INFO_END, ISC_INFO_END]);
        assert_eq!(parse_records(&other).unwrap().insert, 5);
        // malformados nunca dao panic e nunca inventam contagem
        let good = records_buf(1, 0, 0, 0);
        for cut in 0..good.len() {
            let _ = parse_records(&good[..cut]);
        }
        assert!(parse_records(&[]).is_none());
        assert!(parse_records(&[ISC_INFO_SQL_RECORDS, 2, 0, 99, 0]).is_none());
        assert!(parse_records(&[ISC_INFO_SQL_RECORDS, 5, 0, 15, 9, 0, 1, 2]).is_none());
        assert!(parse_records(&[ISC_INFO_SQL_STMT_TYPE, 0, 0]).is_none());
    }

    #[test]
    fn dml_returns_the_real_count_with_both_responses_consumed() {
        let mut bytes = response(0, &[]); // execute
        bytes.extend(response_buf(0, &records_buf(1, 0, 0, 0), &[])); // info
        bytes.extend(response(9, &[])); // proxima resposta
        let mut wp = wire(bytes, 3);
        let n = wp
            .execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_UPDATE)
            .unwrap();
        assert_eq!(n, Some(1));
        assert_eq!(wp.op_response().unwrap().0, 9);
        // INSERT de varias linhas
        let mut bytes = response(0, &[]);
        bytes.extend(response_buf(0, &records_buf(0, 0, 0, 3), &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_INSERT).unwrap(), Some(3));
        // zero linhas (UPDATE que nao casou)
        let mut bytes = response(0, &[]);
        bytes.extend(response_buf(0, &records_buf(0, 0, 0, 0), &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_UPDATE).unwrap(), Some(0));
    }

    #[test]
    fn dml_failure_keeps_the_wire_aligned_and_the_execute_error_wins() {
        // execute com erro SQL; o pedido de contagem tambem responde (erro); depois a seguinte.
        let mut bytes = response(0, &gds_error());
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        assert!(matches!(
            wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_DELETE),
            Err(Error::FirebirdError(_))
        ));
        assert_eq!(wp.op_response().unwrap().0, 9);
        // so o pedido de contagem falha: o DML valeu, a contagem fica DESCONHECIDA (None), nunca 0
        let mut bytes = response(0, &[]);
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_UPDATE).unwrap(), None);
        assert_eq!(wp.op_response().unwrap().0, 9);
        // statement que nao tem contagem (DDL): uma resposta so
        let mut bytes = response(0, &[]);
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_DDL).unwrap(), Some(0));
        assert_eq!(wp.op_response().unwrap().0, 9);
    }

    #[test]
    fn legacy_rowcount_reads_the_buffer_not_the_oid() {
        let mut bytes = response_buf(0, &records_buf(0, 0, 42, 0), &[]);
        bytes.extend(response_buf(0, &records_buf(2, 3, 0, 4), &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.rowcount(1, ISC_INFO_SQL_STMT_SELECT).unwrap(), 42);
        // DML: so o contador do proprio tipo (update=2), nao a soma dos tres
        assert_eq!(wp.rowcount(1, ISC_INFO_SQL_STMT_UPDATE).unwrap(), 2);
    }

    #[test]
    fn tpb_read_only_levels_force_read_and_read_consistency_is_a_read_committed_mode() {
        use crate::transaction::{IsolationLevel, LockWait, TransactionOptions};
        // *ReadOnly sem a flag `read_only`: continua sendo leitura
        for level in [
            IsolationLevel::ReadCommittedReadOnly,
            IsolationLevel::SnapshotReadOnly,
        ] {
            let tpb = WireProtocol::tpb(&TransactionOptions::new().isolation_level(level));
            assert!(tpb.contains(&ISC_TPB_READ), "{level:?}");
            assert!(!tpb.contains(&ISC_TPB_WRITE), "{level:?}");
        }
        // sem nivel read-only e sem a flag: escrita
        let tpb = WireProtocol::tpb(&TransactionOptions::new());
        assert_eq!(
            tpb,
            vec![ISC_TPB_VERSION3, ISC_TPB_WRITE, ISC_TPB_WAIT, ISC_TPB_READ_COMMITTED, ISC_TPB_REC_VERSION]
        );
        // a flag sozinha tambem impoe leitura
        let tpb = WireProtocol::tpb(&TransactionOptions::new().read_only(true).lock_wait(LockWait::NoWait));
        assert_eq!(&tpb[..3], &[ISC_TPB_VERSION3, ISC_TPB_READ, ISC_TPB_NOWAIT]);
        // read consistency = read_committed + read_consistency
        let tpb = WireProtocol::tpb(&TransactionOptions::new().isolation_level(IsolationLevel::ReadConsistency));
        let at = tpb.iter().position(|b| *b == ISC_TPB_READ_COMMITTED).unwrap();
        assert_eq!(tpb[at + 1], ISC_TPB_READ_CONSISTENCY);
    }

    #[test]
    fn op_sql_response_handles_more_than_128_columns() {
        let mut columns = Vec::new();
        for _ in 0..200 {
            let mut x = XSQLVar::new();
            x.sqltype = SQL_TYPE_SHORT;
            x.sqllen = 2;
            columns.push(x);
        }
        let mut bytes = u32b(OP_SQL_RESPONSE);
        bytes.extend(u32b(1));
        let mut bitmap = vec![0u8; 28]; // 25 bytes alinhados a 4
        bitmap[150 / 8] |= 1 << (150 % 8);
        bytes.extend(&bitmap);
        for i in 0..200u32 {
            if i != 150 {
                bytes.extend(u32b(i));
            }
        }
        let mut wp = wire(bytes, 3);
        let row = wp.op_sql_response(1, &columns).unwrap().rows.remove(0);
        assert_eq!(row.len(), 200);
        assert!(matches!(row[150], CellValue::Null));
        assert!(matches!(row[149], CellValue::Short(149)));
        assert!(matches!(row[199], CellValue::Short(199)));
    }

    #[test]
    fn singleton_returns_one_row_or_none_and_leaves_the_wire_aligned() {
        let mut column = XSQLVar::new();
        column.sqltype = SQL_TYPE_SHORT;
        column.sqllen = 2;
        let mut bytes = u32b(OP_SQL_RESPONSE);
        bytes.extend(u32b(1));
        bytes.extend([0u8; 4]);
        bytes.extend(u32b(7));
        bytes.extend(response(0, &[]));
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        let row = wp.execute_singleton(1, 1, &[], &[], &[column]).unwrap().rows.remove(0);
        assert!(matches!(row[0], CellValue::Short(7)));
        assert_eq!(wp.op_response().unwrap().0, 9);
        // sem linha (count = 0)
        let mut column = XSQLVar::new();
        column.sqltype = SQL_TYPE_SHORT;
        let mut bytes = u32b(OP_SQL_RESPONSE);
        bytes.extend(u32b(0));
        bytes.extend(response(0, &[]));
        let mut wp = wire(bytes, 3);
        assert!(wp.execute_singleton(1, 1, &[], &[], &[column]).unwrap().rows.is_empty());
    }


    // ===================== rodada 3: contagem desconhecida, singleton lazy, B, create_blob =====================

    #[test]
    fn dml_needs_the_counter_of_its_own_statement_type() {
        // resposta so com o contador de SELECT (sem INSERT/UPDATE/DELETE): contagem desconhecida
        let mut select_only = vec![ISC_INFO_SQL_RECORDS, 9, 0, 13, 4, 0, 5, 0, 0, 0];
        select_only.extend([ISC_INFO_END, ISC_INFO_END]);
        for stmt_type in [
            ISC_INFO_SQL_STMT_INSERT,
            ISC_INFO_SQL_STMT_UPDATE,
            ISC_INFO_SQL_STMT_DELETE,
        ] {
            let mut bytes = response(0, &[]);
            bytes.extend(response_buf(0, &select_only, &[]));
            let mut wp = wire(bytes, 3);
            assert_eq!(wp.execute_dml(1, 1, &[], stmt_type).unwrap(), None, "{stmt_type}");
        }
        // so o contador de outro tipo (ex.: update num INSERT): tambem desconhecida
        let mut update_only = vec![ISC_INFO_SQL_RECORDS, 9, 0, 15, 4, 0, 3, 0, 0, 0];
        update_only.extend([ISC_INFO_END, ISC_INFO_END]);
        let mut bytes = response(0, &[]);
        bytes.extend(response_buf(0, &update_only, &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_INSERT).unwrap(), None);
        let mut bytes = response(0, &[]);
        bytes.extend(response_buf(0, &update_only, &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_UPDATE).unwrap(), Some(3));
        // o contador do proprio tipo, mesmo zero, vale
        let mut bytes = response(0, &[]);
        bytes.extend(response_buf(0, &records_buf(0, 0, 0, 0), &[]));
        let mut wp = wire(bytes, 3);
        assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_DELETE).unwrap(), Some(0));
    }

    #[test]
    fn dml_with_missing_or_malformed_count_is_unknown_never_zero() {
        for info in [
            Vec::new(),
            vec![ISC_INFO_SQL_RECORDS, 2, 0, 99, 0],
            vec![ISC_INFO_SQL_STMT_TYPE, 0, 0],
        ] {
            let mut bytes = response(0, &[]);
            bytes.extend(response_buf(0, &info, &[]));
            let mut wp = wire(bytes, 3);
            assert_eq!(wp.execute_dml(1, 1, &[], ISC_INFO_SQL_STMT_UPDATE).unwrap(), None);
        }
    }

    #[test]
    fn singleton_drains_pending_lazy_responses_before_the_row() {
        let mut column = XSQLVar::new();
        column.sqltype = SQL_TYPE_SHORT;
        column.sqllen = 2;
        // duas limpezas lazy pendentes (uma com erro SQL), depois a linha e a resposta final
        let mut bytes = response(0, &[]);
        bytes.extend(response(0, &gds_error()));
        bytes.extend(u32b(OP_SQL_RESPONSE));
        bytes.extend(u32b(1));
        bytes.extend([0u8; 4]);
        bytes.extend(u32b(7));
        bytes.extend(response(0, &[]));
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        wp.lazy_response_count = 2;
        let row = wp.execute_singleton(1, 1, &[], &[], &[column]).unwrap().rows.remove(0);
        assert!(matches!(row[0], CellValue::Short(7)));
        assert_eq!(wp.lazy_response_count, 0);
        assert_eq!(wp.op_response().unwrap().0, 9, "fio desalinhado");
    }

    #[test]
    fn singleton_with_an_unexpected_opcode_or_a_benign_response_invalidates_the_channel() {
        let mut column = XSQLVar::new();
        column.sqltype = SQL_TYPE_SHORT;
        // opcode que nao e linha nem resposta
        let mut wp = wire(u32b(OP_FETCH_RESPONSE), 3);
        assert!(wp.execute_singleton(1, 1, &[], &[], &[XSQLVar::new()]).is_err());
        assert!(wp.channel_failed());
        // resposta benigna no lugar da linha
        let mut wp = wire(response(0, &[]), 3);
        assert!(wp.execute_singleton(1, 1, &[], &[], &[column]).is_err());
        assert!(wp.channel_failed());
    }

    #[test]
    fn server_public_key_field_is_validated() {
        let field = |announced: u16, digits: &[u8]| {
            let mut v = announced.to_le_bytes().to_vec();
            v.extend_from_slice(digits);
            v
        };
        assert_eq!(parse_server_public(&field(2, b"0f")), Some(BigInt::from(15u32)));
        // tamanho anunciado diferente do recebido (curto ou longo), zero, ausente
        assert!(parse_server_public(&field(3, b"0f")).is_none());
        assert!(parse_server_public(&field(1, b"0f")).is_none());
        assert!(parse_server_public(&field(0, b"")).is_none());
        assert!(parse_server_public(&[]).is_none());
        assert!(parse_server_public(&[2]).is_none());
        // sinal e nao-hexa nao passam (o parser de BigInt aceitaria '+')
        assert!(parse_server_public(&field(3, b"+0f")).is_none());
        assert!(parse_server_public(&field(2, b"zz")).is_none());
        assert!(parse_server_public(&field(2, b"0 ")).is_none());
        // 0, maior que o grupo (mais de 256 digitos) e igual a N
        assert!(parse_server_public(&field(1, b"0")).is_none());
        let long = vec![b'1'; 257];
        assert!(parse_server_public(&field(257, &long)).is_none());
        let n = "E67D2E994B2F900C3F41F08F5BB2627ED0D49EE1FE767A52EFCD565CD6E768812C3E1E9CE8F0A8BEA6CB13CD29DDEBF7A96D4A93B55D488DF099A15C89DCB0640738EB2CBDD9A8F7BAB561AB1B0DC1C6CDABF303264A08D1BCA932D1F1EE428B619D970F342ABA9A65793B8B2F041AE5364350C16F735F56ECBCA87BD57B29E7";
        assert!(parse_server_public(&field(n.len() as u16, n.as_bytes())).is_none());
    }

    // ---- pedidos conferidos byte a byte ----

    use crate::fake_server::{FakeServer, Step, join};

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| u32b(*v)).collect()
    }

    /// Protocolo e modo de resposta de um servidor que aceita respostas adiadas.
    fn lazy_wire(server: &FakeServer, protocol: i32) -> WireProtocol {
        let mut wp = server.wire();
        wp.protocol_version = protocol;
        wp.accept_type = PTYPE_LAZY_SEND;
        wp
    }

    /// Prazo do comando a partir do 16, tipo de cursor (sempre 0) a partir do 18 e tamanho do
    /// BLOB em linha a partir do 19.
    #[test]
    fn execute_carries_the_extra_fields_of_each_protocol() {
        for (protocol, extra) in [(15, &[][..]), (16, &[0]), (17, &[0]), (18, &[0, 0]), (19, &[0, 0, 65535])] {
            let blr = [5, 2, 4, 0, 0];
            let server = FakeServer::new(vec![
                Step::Expect(join(&[words(&[OP_EXECUTE, 5, 77, 0, 0, 0]), words(extra)])),
                Step::Send(response(0, &[])),
                Step::Expect(join(&[words(&[OP_EXECUTE2, 5, 77, 0, 0, 0]), xdr(&blr), u32b(0), words(extra)])),
                Step::Send(response(0, &[])),
            ]);
            let mut wp = lazy_wire(&server, protocol);
            wp.op_execute(5, 77, &[]).unwrap();
            wp.op_response().unwrap();
            wp.op_execute2(5, 77, &[], &blr).unwrap();
            wp.op_response().unwrap();
            drop(wp);
            server.verify();
        }
    }

    /// O servidor escolhe o de maior peso que conhece: o mais novo tem de pesar mais.
    #[test]
    fn the_newest_protocol_weighs_most_and_max_protocol_cuts_the_list() {
        let offered = |extra: &str| {
            let url = format!("firebird://u:p@127.0.0.1/db{extra}");
            let (_, options) = ConnParams::from_url(&url).unwrap();
            let entries = protocol_list(&options);
            let number = |e: &Vec<u8>, at: usize| u32::from_be_bytes(e[at..at + 4].try_into().unwrap());
            entries.iter().map(|e| (number(e, 0) & 0x7fff, number(e, 16))).collect::<Vec<_>>()
        };
        let all = offered("");
        assert_eq!(all.iter().map(|e| e.0).collect::<Vec<_>>(), [13, 14, 15, 16, 17, 18, 19]);
        assert!(all.windows(2).all(|w| w[0].1 < w[1].1), "{all:?}");
        assert_eq!(offered("?max_protocol=17"), all[..5]);
        assert_eq!(offered("?max_protocol=13"), all[..1]);
    }

    fn put_request(size: usize) -> Vec<u8> {
        join(&[words(&[OP_PUT_SEGMENT, 4, size as u32]), xdr(&vec![7u8; size])])
    }
    fn create_steps() -> Vec<Step> {
        vec![
            Step::Expect(words(&[OP_CREATE_BLOB2, 0, 77, 0, 0])),
            Step::Send(response(4, &[])),
        ]
    }
    fn answers(n: usize) -> Vec<u8> {
        join(&vec![response(0, &[]); n])
    }
    fn other_error() -> Vec<u8> {
        words(&[ISC_ARG_GDS, 335544344])
    }
    /// Grava um BLOB de `size` bytes e confere que a conexao segue alinhada.
    fn write(steps: Vec<Step>, size: usize) -> Result<Vec<u8>, String> {
        let mut all = create_steps();
        all.extend(steps);
        all.push(Step::Expect(words(&[OP_COMMIT, 77])));
        all.push(Step::Send(response(9, &[])));
        let server = FakeServer::new(all);
        let mut wp = lazy_wire(&server, 19);
        let result = wp.create_blob(&vec![7u8; size], 77).map_err(|e| format!("{e:?}"));
        wp.op_commit(77).unwrap();
        assert_eq!(wp.op_response().unwrap().0, 9, "sobrou ou faltou resposta no fio");
        drop(wp);
        server.verify();
        result
    }

    #[test]
    fn a_blob_is_written_in_groups_and_closed_with_the_last_one() {
        let close = words(&[OP_CLOSE_BLOB, 4]);
        // vazio: so o fechamento
        write(vec![Step::Expect(close.clone()), Step::Send(answers(1))], 0).unwrap();
        // pequeno: tudo num envio
        write(vec![Step::Expect(join(&[put_request(10), close.clone()])), Step::Send(answers(2))], 10).unwrap();
        // 600.000 bytes: 8 + 8 + 3 pedacos
        let group = join(&vec![put_request(32000); 8]);
        let last = join(&[put_request(32000), put_request(32000), put_request(24000), close]);
        let id = write(
            vec![
                Step::Expect(group.clone()),
                Step::Send(answers(8)),
                Step::Expect(group),
                Step::Send(answers(8)),
                Step::Expect(last),
                Step::Send(answers(4)),
            ],
            600_000,
        )
        .unwrap();
        assert_eq!(id.len(), 8);
    }

    /// Pedaco recusado antes do ultimo grupo: le o grupo todo, cancela o BLOB e le a resposta.
    #[test]
    fn a_refused_segment_cancels_the_blob_after_reading_the_whole_group() {
        let refused = join(&[answers(2), response(0, &gds_error()), answers(4), response(0, &other_error())]);
        let error = write(
            vec![
                Step::Expect(join(&vec![put_request(32000); 8])),
                Step::Send(refused),
                Step::Expect(words(&[OP_CANCEL_BLOB, 4])),
                Step::Send(answers(1)),
            ],
            300_000,
        )
        .unwrap_err();
        assert!(error.contains("arithmetic"), "{error}");
    }

    /// No ultimo grupo o fechamento ja foi: nao se manda outro, e o erro dele tambem conta.
    #[test]
    fn a_refused_segment_or_close_in_the_last_group_is_returned_without_a_second_close() {
        let sent = join(&[put_request(32000), put_request(8), words(&[OP_CLOSE_BLOB, 4])]);
        for (case, reply) in [
            ("pedaco", join(&[response(0, &gds_error()), answers(1), response(0, &other_error())])),
            ("fechamento", join(&[answers(2), response(0, &gds_error())])),
        ] {
            let error = write(vec![Step::Expect(sent.clone()), Step::Send(reply)], 32008).unwrap_err();
            assert!(error.contains("arithmetic"), "{case}: {error}");
        }
    }

    /// Servidor sem respostas adiadas nao conhece "o ultimo objeto": abre, espera o numero e so
    /// entao pede os pedacos.
    #[test]
    fn without_lazy_answers_the_blob_is_opened_before_the_first_segment_is_requested() {
        let get = words(&[OP_GET_SEGMENT, 9, 65535, 0]);
        let server = FakeServer::new(vec![
            Step::Expect(join(&[words(&[OP_OPEN_BLOB2, 0, 77]), vec![3; 8]])),
            Step::Send(response(9, &[])),
            Step::Expect(join(&vec![get; 4])),
            Step::Send(join(&[
                response_buf(0, &[1, 0, b'a'], &[]),
                response_buf(2, &[1, 0, b'b'], &[]),
                response(2, &[]),
                response(2, &[]),
            ])),
            Step::Expect(words(&[OP_CLOSE_BLOB, 9])),
            Step::Send(response(0, &[])),
        ]);
        let mut wp = server.wire();
        assert_eq!(wp.get_blob_segments(&vec![3; 8], 77).unwrap(), b"ab");
        drop(wp);
        server.verify();
    }

    #[test]
    fn create_blob_restores_the_buffer_and_closes_the_handle_on_error() {
        // create ok (handle 4); o put_segment responde erro SQL; o close de limpeza e respondido;
        // por fim a resposta que prova o alinhamento.
        let mut bytes = response(4, &[]);
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &[]));
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        wp.write_buf = vec![1, 2, 3];
        let result = wp.create_blob(&[7u8; 10], 1);
        assert!(matches!(result, Err(Error::FirebirdError(_))));
        assert_eq!(wp.write_buf, vec![1, 2, 3], "buffer suspenso restaurado");
        assert_eq!(wp.op_response().unwrap().0, 9, "close_blob de limpeza nao consumido");
    }

    #[test]
    fn create_blob_success_returns_the_id_after_closing_synchronously() {
        let mut bytes = response(4, &[]);
        bytes.extend(response(0, &[])); // put_segment
        bytes.extend(response(0, &[])); // close
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        let id = wp.create_blob(&[7u8; 10], 1).unwrap();
        assert_eq!(id.len(), 8);
        assert_eq!(wp.op_response().unwrap().0, 9);
        // BLOB vazio: nenhum put_segment
        let mut bytes = response(4, &[]);
        bytes.extend(response(0, &[])); // close
        bytes.extend(response(9, &[]));
        let mut wp = wire(bytes, 3);
        wp.create_blob(&[], 1).unwrap();
        assert_eq!(wp.op_response().unwrap().0, 9);
    }

}
