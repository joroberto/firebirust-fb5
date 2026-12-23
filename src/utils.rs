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

use super::error::ValueError;
use std::io::prelude::*;
use std::str;

use encoding_rs::Encoding;
use chrono;
use chrono::TimeZone;
use chrono_tz;
use digest::Digest;
use sha1::Sha1;
use hex;
use num_bigint::{BigInt, BigUint, Sign};

use super::tz_map;

pub fn int32_to_bytes(i: i32) -> [u8; 4] {
    // little endian i32 to Vec<u8>
    i32::to_ne_bytes(i.to_le())
}

pub fn uint32_to_bytes(i: u32) -> [u8; 4] {
    // little endian u32 to Vec<u8>
    u32::to_ne_bytes(i.to_le())
}

pub fn bint128_to_bytes(i: i128) -> [u8; 16] {
    // big endian i128 to Vec<u8>
    i128::to_ne_bytes(i.to_be())
}

pub fn bint64_to_bytes(i: i64) -> [u8; 8] {
    // big endian i64 to Vec<u8>
    i64::to_ne_bytes(i.to_be())
}

pub fn bint32_to_bytes(i: i32) -> [u8; 4] {
    // big endian i32 to Vec<u8>
    i32::to_ne_bytes(i.to_be())
}

pub fn ubint32_to_bytes(i: u32) -> [u8; 4] {
    // big endian u32 to Vec<u8>
    u32::to_ne_bytes(i.to_be())
}

pub fn int16_to_bytes(i: u16) -> [u8; 2] {
    // little endian u16 to Vec<u8>
    u16::to_ne_bytes(i.to_le())
}

pub fn f32_to_bytes(f: f32) -> [u8; 4] {
    // Firebird wire protocol uses big-endian for floats
    f.to_be_bytes()
}

pub fn f64_to_bytes(f: f64) -> [u8; 8] {
    // Firebird wire protocol uses big-endian for floats
    f.to_be_bytes()
}

pub fn bytes_to_str(b: &[u8]) -> String {
    if let Ok(s) = str::from_utf8(b) {
        return s.to_string();
    }
    // Fallback to ISO-8859-1 for legacy databases
    let enc = Encoding::for_label(b"iso-8859-1").unwrap();
    let (cow, _, _) = enc.decode(b);
    cow.into_owned()
}

pub fn bytes_to_rtrim_str(b: &[u8]) -> String {
    if let Ok(s) = str::from_utf8(b) {
        return s.trim_end_matches(' ').to_string();
    }
    // Fallback to ISO-8859-1 for legacy databases
    let enc = Encoding::for_label(b"iso-8859-1").unwrap();
    let (cow, _, _) = enc.decode(b);
    cow.trim_end_matches(' ').to_string()
}

pub fn bytes_to_int32(b: &[u8]) -> i32 {
    let tmp: [u8; 4] = [b[0], b[1], b[2], b[3]];
    i32::from_ne_bytes(tmp)
}

pub fn bytes_to_bint32(b: &[u8]) -> i32 {
    let tmp: [u8; 4] = [b[3], b[2], b[1], b[0]];
    i32::from_ne_bytes(tmp)
}

pub fn bytes_to_uint32(b: &[u8]) -> u32 {
    // little endian u32
    ((b[0] as u32) << 0) + ((b[1] as u32) << 8) + ((b[2] as u32) << 16) + ((b[3] as u32) << 24)
}

pub fn bytes_to_buint32(b: &[u8]) -> u32 {
    // big endian u32
    ((b[0] as u32) << 24) + ((b[1] as u32) << 16) + ((b[2] as u32) << 8) + ((b[3] as u32) << 0)
}

pub fn bytes_to_int16(b: &[u8]) -> i16 {
    let tmp: [u8; 2] = [b[0], b[1]];
    i16::from_ne_bytes(tmp)
}

pub fn bytes_to_bint16(b: &[u8]) -> i16 {
    let tmp: [u8; 2] = [b[1], b[0]];
    i16::from_ne_bytes(tmp)
}

pub fn bytes_to_uint16(b: &[u8]) -> u16 {
    // little endian u16
    ((b[0] as u16) << 0) + ((b[1] as u16) << 8)
}

pub fn bytes_to_buint16(b: &[u8]) -> u16 {
    // big endian u16
    ((b[0] as u16) << 8) + ((b[1] as u16) << 0)
}

pub fn bytes_to_int64(b: &[u8]) -> i64 {
    let tmp: [u8; 8] = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
    i64::from_ne_bytes(tmp)
}

pub fn bytes_to_bint64(b: &[u8]) -> i64 {
    let tmp: [u8; 8] = [b[7], b[6], b[5], b[4], b[3], b[2], b[1], b[0]];
    i64::from_ne_bytes(tmp)
}

pub fn bytes_to_uint128(b: &[u8]) -> u128 {
    let tmp: [u8; 16] = [
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15],
    ];
    u128::from_ne_bytes(tmp)
}

pub fn bytes_to_int128(b: &[u8]) -> i128 {
    let tmp: [u8; 16] = [
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15],
    ];
    i128::from_ne_bytes(tmp)
}

pub fn bytes_to_bint128(b: &[u8]) -> i128 {
    let tmp: [u8; 16] = [
        b[15], b[14], b[13], b[12], b[11], b[10], b[9], b[8], b[7], b[6], b[5], b[4], b[3], b[2],
        b[1], b[0],
    ];
    i128::from_ne_bytes(tmp)
}

pub fn bytes_to_uint64(b: &[u8]) -> u64 {
    // little endian u64
    ((b[0] as u64) << 0)
        + ((b[1] as u64) << 8)
        + ((b[2] as u64) << 16)
        + ((b[3] as u64) << 24)
        + ((b[4] as u64) << 32)
        + ((b[5] as u64) << 40)
        + ((b[6] as u64) << 48)
        + ((b[7] as u64) << 56)
}

pub fn bytes_to_buint64(b: &[u8]) -> u64 {
    // big endian u64
    ((b[0] as u64) << 56)
        + ((b[1] as u64) << 48)
        + ((b[2] as u64) << 40)
        + ((b[3] as u64) << 32)
        + ((b[4] as u64) << 24)
        + ((b[5] as u64) << 16)
        + ((b[6] as u64) << 8)
        + ((b[7] as u64) << 0)
}

pub fn bytes_to_f32(b: &[u8]) -> f32 {
    let tmp: [u8; 4] = [b[3], b[2], b[1], b[0]];
    f32::from_ne_bytes(tmp)
}

pub fn bytes_to_f64(b: &[u8]) -> f64 {
    let tmp: [u8; 8] = [b[7], b[6], b[5], b[4], b[3], b[2], b[1], b[0]];
    f64::from_ne_bytes(tmp)
}

pub fn bytes_to_naive_date(b: &[u8]) -> Result<chrono::NaiveDate, ValueError> {
    let b = b.get(..4).ok_or_else(|| ValueError::new("DATE deve ter 4 bytes"))?;
    // Use i64 to prevent overflow with old dates
    let mut nday = bytes_to_bint32(b) as i64 + 678882;
    let century = (4 * nday - 1) / 146097;
    nday = 4 * nday - 1 - 146097 * century;
    let mut day = nday / 4;

    nday = (4 * day + 3) / 1461;
    day = 4 * day + 3 - 1461 * nday;
    day = (day + 4) / 4;

    let mut month = (5 * day - 3) / 153;
    day = 5 * day - 3 - 153 * month;
    day = (day + 5) / 5;
    let mut year = (100 * century + nday) as i32;
    if month < 10 {
        month += 3;
    } else {
        month -= 9;
        year += 1;
    }

    // Data que o chrono nao representa (valor corrompido ou fora da faixa): erro, nao panic.
    chrono::NaiveDate::from_ymd_opt(year, month as u32, day as u32)
        .ok_or_else(|| ValueError::new("DATE fora da faixa"))
}

pub fn bytes_to_naive_time(b: &[u8]) -> Result<chrono::NaiveTime, ValueError> {
    let b = b.get(..4).ok_or_else(|| ValueError::new("TIME deve ter 4 bytes"))?;
    let n = bytes_to_buint32(b);
    let mut s = n / 10000;
    let mut m = s / 60;
    let h = m / 60;
    m = m % 60;
    s = s % 60;
    chrono::NaiveTime::from_hms_nano_opt(h, m, s, (n % 10000) * 100000)
        .ok_or_else(|| ValueError::new("TIME fora da faixa"))
}

/// Zona do Firebird por id; id desconhecido (tabela interna mais velha que o servidor) e erro.
fn zone_by_id(b: &[u8]) -> Result<chrono_tz::Tz, ValueError> {
    let raw = b.get(..2).ok_or_else(|| ValueError::new("fuso truncado"))?;
    let id = bytes_to_buint16(raw);
    if id == 0 {
        return Ok(chrono_tz::UTC);
    }
    tz_map::timezone_name_by_id(id)
        .and_then(|name| name.parse::<chrono_tz::Tz>().ok())
        .ok_or_else(|| ValueError::new(&format!("fuso desconhecido (id {id})")))
}

/// Hora local -> instante: horario ambiguo (fim do horario de verao) fica com o primeiro; hora
/// que nao existe (salto) e erro.
fn resolve_local(
    zone: chrono_tz::Tz,
    dt: chrono::NaiveDateTime,
) -> Result<chrono::DateTime<chrono_tz::Tz>, ValueError> {
    match zone.from_local_datetime(&dt) {
        chrono::LocalResult::Single(v) => Ok(v),
        chrono::LocalResult::Ambiguous(first, _) => Ok(first),
        chrono::LocalResult::None => Err(ValueError::new("hora local inexistente no fuso")),
    }
}

pub fn bytes_to_time_tz(b: &[u8]) -> Result<(chrono::NaiveTime, chrono_tz::Tz), ValueError> {
    if b.len() < 8 {
        return Err(ValueError::new("TIME WITH TIME ZONE deve ter 8 bytes"));
    }
    let time = bytes_to_naive_time(&b[..4])?;
    let timezone = zone_by_id(&b[4..6])?;
    let offset = if &b[4..6] == b"\x00\x00" { timezone } else { zone_by_id(&b[6..8])? };
    let date = chrono::Utc::now().date_naive();
    let dt = chrono::NaiveDateTime::new(date, time);
    let tz_aware = resolve_local(timezone, dt)?.with_timezone(&offset);
    Ok((tz_aware.time(), offset))
}

pub fn bytes_to_naive_date_time(b: &[u8]) -> Result<chrono::NaiveDateTime, ValueError> {
    if b.len() < 8 {
        return Err(ValueError::new("TIMESTAMP deve ter 8 bytes"));
    }
    let date = bytes_to_naive_date(&b[..4])?;
    let time = bytes_to_naive_time(&b[4..8])?;

    Ok(chrono::NaiveDateTime::new(date, time))
}

pub fn bytes_to_date_time_tz(b: &[u8]) -> Result<chrono::DateTime<chrono_tz::Tz>, ValueError> {
    if b.len() < 12 {
        return Err(ValueError::new("TIMESTAMP WITH TIME ZONE deve ter 12 bytes"));
    }
    let dt = bytes_to_naive_date_time(&b[..8])?;
    if &b[8..10] == b"\x00\x00" {
        return resolve_local(chrono_tz::UTC, dt);
    }
    let timezone = zone_by_id(&b[8..10])?;
    let offset = zone_by_id(&b[10..12])?;
    Ok(resolve_local(timezone, dt)?.with_timezone(&offset))
}

/// Como `big_int_from_hex_string`, mas texto invalido vindo do servidor e `None`, nao panic.
pub fn try_big_int_from_hex_string(s: &[u8]) -> Option<BigInt> {
    BigInt::parse_bytes(s, 16)
}

pub fn big_int_from_hex_string(s: &[u8]) -> BigInt {
    BigInt::parse_bytes(s, 16).unwrap()
}

pub fn big_int_from_string(s: &[u8]) -> BigInt {
    BigInt::parse_bytes(s, 10).unwrap()
}

pub fn big_uint_from_string(s: &[u8]) -> BigUint {
    BigUint::parse_bytes(s, 10).unwrap()
}

/// Zera o conteudo de uma `String` (melhor esforco: escrita volatil, para o compilador nao a
/// descartar) e a deixa vazia.
pub fn wipe_string(s: &mut String) {
    // SAFETY: so escreve bytes zero (UTF-8 valido) dentro do buffer ja alocado da String.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}

/// Bytes de grandeza (big-endian, sem sinal) do inteiro; zero vira `[0]`. Nunca panic: quem
/// precisa de valor positivo valida antes (a sessao SRP recusa zero com erro).
pub fn big_int_to_bytes(i: &BigInt) -> Vec<u8> {
    let (_, v) = i.to_bytes_be();
    v
}

pub fn bytes_to_big_int(b: &[u8]) -> BigInt {
    BigInt::from_bytes_be(Sign::Plus, b)
}

pub fn big_int_to_sha1_hex(i: &BigInt) -> String {
    let mut hasher = Sha1::new();
    hasher.update(&big_int_to_bytes(i));
    hex::encode(hasher.finalize())
}

pub fn big_int_to_sha1(i: &BigInt) -> Vec<u8> {
    hex::decode(big_int_to_sha1_hex(i)).unwrap()
}

pub fn xdr_bytes(b: &[u8]) -> Vec<u8> {
    let mut write_buf: Vec<u8> = Vec::new();
    let n: usize = b.len();
    write_buf.write(&(n as u32).to_be_bytes()).unwrap();
    write_buf.write(b).unwrap();
    let mut padding: usize = 0;
    if n % 4 != 0 {
        padding = 4 - n % 4;
    }
    for _ in 0..padding {
        write_buf.push(0);
    }
    write_buf
}

pub fn bytes_to_blr(b: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let n = b.len();
    let mut v: Vec<u8> = Vec::new();
    v.write(b).unwrap();
    let mut padding: usize = 0;
    if n % 4 != 0 {
        padding = 4 - n % 4;
    }
    for _ in 0..padding {
        v.push(0u8);
    }
    let blr: Vec<u8> = vec![14, (n & 255) as u8, (n >> 8) as u8];
    (blr, v)
}

pub fn convert_date(year: i32, month: u32, day: u32) -> [u8; 4] {
    // Convert date to BLR format data
    // Use i64 to prevent overflow with old dates
    let i = month as i64 + 9;
    let jy = year as i64 + (i / 12) - 1;
    let jm = i % 12;
    let c = jy / 100;
    let j = (146097 * c) / 4 + (1461 * (jy - 100 * c)) / 4 + (153 * jm + 2) / 5 + day as i64 - 678882;
    bint32_to_bytes(j as i32)
}

pub fn convert_time(hour: u32, minute: u32, second: u32, nanosecond: u32) -> [u8; 4] {
    // Convert time to BLR format time (1/10000 of a second units)
    // nanoseconds need to be converted to these units: ns / 100000
    let n = (hour * 3600 + minute * 60 + second) * 10000 + nanosecond / 100000;
    bint32_to_bytes(n as i32)
}

/// Escolhe o plugin de criptografia de fio a partir do bloco do servidor. Bloco mal formado
/// (tamanho que passa do fim, nonce curto) e erro, nunca panic nem "sem criptografia" calado.
pub fn guess_wire_crypt(buf: &[u8]) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let malformed = "bloco de criptografia de fio mal formado";
    let mut available_plugins = vec![];
    let mut plugin_nonce = vec![];

    let mut i: usize = 0;
    while i < buf.len() {
        let k = buf[i];
        i += 1;
        let ln = *buf.get(i).ok_or(malformed)? as usize;
        i += 1;
        let v = buf.get(i..i + ln).ok_or(malformed)?;
        i += ln;
        if k == 1 {
            let s = str::from_utf8(v).map_err(|_| malformed)?;
            available_plugins = s.split(' ').collect();
        } else if k == 3 {
            plugin_nonce.push(v);
        }
    }
    if available_plugins.contains(&"ChaCha64") {
        for nonce in &plugin_nonce {
            if nonce.len() >= 9 && &nonce[0..9] == b"ChaCha64\x00" {
                let rest = &nonce[9..];
                if rest.len() != 8 && rest.len() != 12 {
                    return Err(malformed);
                }
                return Ok((b"ChaCha64".to_vec(), rest.to_vec()));
            }
        }
    }
    if available_plugins.contains(&"ChaCha") {
        for nonce in &plugin_nonce {
            if nonce.len() >= 7 && &nonce[0..7] == b"ChaCha\x00" {
                return Ok((
                    b"ChaCha".to_vec(),
                    nonce.get(7..7 + 12).ok_or(malformed)?.to_vec(),
                ));
            }
        }
    }
    if available_plugins.contains(&"Arc4") {
        return Ok((b"Arc4".to_vec(), vec![]));
    }
    Ok((vec![], vec![]))
}

/// Ate o protocolo 15 o servidor lista ChaCha mas nao manda a semente dela: vale a proxima da
/// lista, nunca seguir sem cifra.
#[test]
fn guess_wire_crypt_skips_a_cipher_whose_nonce_did_not_come() {
    let list = b"ChaCha64 ChaCha Arc4";
    let mut block = [&[1, list.len() as u8], &list[..]].concat();
    assert_eq!(guess_wire_crypt(&block).unwrap(), (b"Arc4".to_vec(), vec![]));
    block.extend([&[3, 19], &b"ChaCha\x00abcdefghijkl"[..]].concat());
    assert_eq!(guess_wire_crypt(&block).unwrap(), (b"ChaCha".to_vec(), b"abcdefghijkl".to_vec()));
    block.extend([&[3, 17], &b"ChaCha64\x0012345678"[..]].concat());
    assert_eq!(guess_wire_crypt(&block).unwrap(), (b"ChaCha64".to_vec(), b"12345678".to_vec()));
}

#[test]
fn guess_wire_crypt_rejects_malformed_blocks_without_panic() {
    // tamanho declarado passa do fim
    assert!(guess_wire_crypt(&[1, 9, b'A']).is_err());
    // chave sem byte de tamanho
    assert!(guess_wire_crypt(&[1]).is_err());
    // nonce curto demais para o plugin
    let mut block = vec![1, 6];
    block.extend_from_slice(b"ChaCha");
    block.extend_from_slice(&[3, 3, b'a', b'b', b'c']);
    assert_eq!(guess_wire_crypt(&block).unwrap(), (vec![], vec![]));
    let mut short = vec![1, 6];
    short.extend_from_slice(b"ChaCha");
    short.extend_from_slice(&[3, 9]);
    short.extend_from_slice(b"ChaCha\x00ab");
    assert!(guess_wire_crypt(&short).is_err());
    assert_eq!(guess_wire_crypt(&[]).unwrap(), (vec![], vec![]));
    let mut arc4 = vec![1, 4];
    arc4.extend_from_slice(b"Arc4");
    assert_eq!(guess_wire_crypt(&arc4).unwrap(), (b"Arc4".to_vec(), vec![]));
}
