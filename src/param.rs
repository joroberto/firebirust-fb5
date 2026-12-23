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

use super::*;
use chrono;
use chrono::{Datelike, Timelike};
use chrono_tz;
use rust_decimal::Decimal;
use std::io::prelude::*;

#[derive(PartialEq, Debug, Clone)]
pub enum Param {
    Null,
    Text(String),
    Short(i16),
    Long(i32),
    Int64(i64),
    Int128(i128),
    Time(chrono::NaiveTime),
    Date(chrono::NaiveDate),
    TimeStamp(chrono::NaiveDateTime),
    Float(f32),
    Double(f64),
    Blob(Vec<u8>),
    TimeStampTZ(chrono::DateTime<chrono_tz::Tz>),
    // TimeTz(??),
    Decimal(Decimal),
    Boolean(bool),
}

impl From<&str> for Param {
    fn from(v: &str) -> Param {
        Param::Text(v.to_string())
    }
}

impl From<String> for Param {
    fn from(v: String) -> Param {
        Param::Text(v)
    }
}

impl From<i16> for Param {
    fn from(v: i16) -> Param {
        Param::Short(v)
    }
}

impl From<i32> for Param {
    fn from(v: i32) -> Param {
        Param::Long(v)
    }
}

impl From<i64> for Param {
    fn from(v: i64) -> Param {
        Param::Int64(v)
    }
}

impl From<i128> for Param {
    fn from(v: i128) -> Param {
        Param::Int128(v)
    }
}

impl From<chrono::NaiveTime> for Param {
    fn from(v: chrono::NaiveTime) -> Param {
        Param::Time(v)
    }
}

impl From<chrono::NaiveDate> for Param {
    fn from(v: chrono::NaiveDate) -> Param {
        Param::Date(v)
    }
}

impl From<chrono::NaiveDateTime> for Param {
    fn from(v: chrono::NaiveDateTime) -> Param {
        Param::TimeStamp(v)
    }
}

impl From<f32> for Param {
    fn from(v: f32) -> Param {
        Param::Float(v)
    }
}

impl From<f64> for Param {
    fn from(v: f64) -> Param {
        Param::Double(v)
    }
}

impl From<&[u8]> for Param {
    fn from(v: &[u8]) -> Param {
        Param::Blob(Vec::from(v))
    }
}

impl From<chrono::DateTime<chrono_tz::Tz>> for Param {
    fn from(v: chrono::DateTime<chrono_tz::Tz>) -> Param {
        Param::TimeStampTZ(v)
    }
}

impl From<Decimal> for Param {
    fn from(v: Decimal) -> Param {
        Param::Decimal(v)
    }
}

impl From<bool> for Param {
    fn from(v: bool) -> Param {
        Param::Boolean(v)
    }
}

/// `Sync` para que `&[&dyn ToSqlParam]` possa atravessar um `.await` numa tarefa de varias threads.
pub trait ToSqlParam: Sync {
    fn to_value_blr_isnull(&self) -> (Vec<u8>, Vec<u8>, bool);

    /// Confere o valor antes de montar o pacote (texto grande demais para o BLR de 16 bits,
    /// por exemplo): recusar aqui evita um pacote desalinhado. Padrao: aceita.
    fn validate(&self) -> Result<(), super::error::Error> {
        Ok(())
    }
}

/// Maior texto que o BLR (`blr_varying`/`blr_text`, tamanho em 16 bits) descreve.
pub(crate) const MAX_TEXT_PARAM: usize = 65535;

impl ToSqlParam for Param {
    fn validate(&self) -> Result<(), super::error::Error> {
        let too_long = |what: &str| {
            Err(super::error::Error::ParamError(super::error::ParamError::new(&format!(
                "{what} acima de {MAX_TEXT_PARAM} bytes: envie como BLOB"
            ))))
        };
        match self {
            Param::Text(s) if s.len() > MAX_TEXT_PARAM => too_long("texto"),
            Param::Decimal(d) if d.to_string().len() > MAX_TEXT_PARAM => too_long("decimal"),
            // Hora local + nome do fuso nao identifica o instante no fim do horario de verao (a
            // mesma hora local ocorre duas vezes): recusa em vez de gravar o instante errado.
            Param::TimeStampTZ(dt) if !local_time_is_unique(dt) => {
                Err(super::error::Error::ParamError(super::error::ParamError::new(
                    "horario ambiguo no fuso (fim do horario de verao): informe em UTC",
                )))
            }
            _ => Ok(()),
        }
    }

    fn to_value_blr_isnull(&self) -> (Vec<u8>, Vec<u8>, bool) {
        let mut value: Vec<u8> = Vec::new();
        let mut blr: Vec<u8> = Vec::new();
        let mut isnull = false;
        match self {
            Param::Null => {
                blr.write(&[14, 0, 0]).unwrap();
                isnull = true;
            }
            Param::Text(s) => {
                let b = s.as_bytes();
                let (b, v) = utils::bytes_to_blr(b);
                value.write(&v).unwrap();
                blr.write(&b).unwrap();
            }
            Param::Short(n) => {
                value.write(&utils::bint32_to_bytes(*n as i32)).unwrap();
                blr.write(&[7, 0]).unwrap();  // BLR 7 = blr_short (SMALLINT)
            }
            Param::Long(n) => {
                value.write(&utils::bint32_to_bytes(*n)).unwrap();
                blr.write(&[8, 0]).unwrap();
            }
            Param::Int64(n) => {
                value.write(&utils::bint64_to_bytes(*n)).unwrap();
                blr.write(&[16, 0]).unwrap();
            }
            Param::Int128(n) => {
                value.write(&utils::bint128_to_bytes(*n)).unwrap();
                blr.write(&[26, 0]).unwrap();
            }
            Param::Time(t) => {
                value
                    .write(&utils::convert_time(
                        t.hour(),
                        t.minute(),
                        t.second(),
                        t.nanosecond(),
                    ))
                    .unwrap();
                blr.write(&[13]).unwrap();
            }
            Param::Date(d) => {
                value
                    .write(&utils::convert_date(d.year(), d.month(), d.day()))
                    .unwrap();
                blr.write(&[12]).unwrap();
            }
            Param::TimeStamp(dt) => {
                let d = dt.date();
                let t = dt.time();
                value
                    .write(&utils::convert_date(d.year(), d.month(), d.day()))
                    .unwrap();
                value
                    .write(&utils::convert_time(
                        t.hour() as u32,
                        t.minute(),
                        t.second(),
                        t.nanosecond(),
                    ))
                    .unwrap();
                blr.write(&[35]).unwrap();
            }
            Param::Float(f) => {
                value.write(&utils::f32_to_bytes(*f)).unwrap();
                blr.write(&[10]).unwrap();
            }
            Param::Double(d) => {
                value.write(&utils::f64_to_bytes(*d)).unwrap();
                blr.write(&[27]).unwrap();
            }
            Param::Blob(b) => {
                // For blobs > 32KB, use BLR 9 (blr_quad) as a marker.
                // The wireprotocol will detect this and use create_blob() properly.
                // For small blobs, inline them like text.
                const INLINE_BLOB_LIMIT: usize = 32 * 1024;
                if b.len() > INLINE_BLOB_LIMIT {
                    // BLR 9 = blr_quad (blob reference, 8 bytes)
                    // We put the raw data in value; wireprotocol will handle it
                    blr.write(&[9, 0]).unwrap();
                    value.write(b).unwrap();
                } else {
                    // Small blobs can be inlined like text
                    let (b, v) = utils::bytes_to_blr(b);
                    value.write(&v).unwrap();
                    blr.write(&b).unwrap();
                }
            }
            Param::TimeStampTZ(dt_tz) => {
                // Texto com o nome do fuso ("2025-12-01 10:00:00.0000 America/Sao_Paulo"): o
                // servidor converte para TIMESTAMP WITH TIME ZONE (antes ia vazio, sem BLR).
                let text = timestamp_tz_text(dt_tz);
                let (b, v) = utils::bytes_to_blr(text.as_bytes());
                value.write(&v).unwrap();
                blr.write(&b).unwrap();
            }
            Param::Decimal(d) => {
                let s = d.to_string();
                let b = s.as_bytes();
                let (b, v) = utils::bytes_to_blr(b);
                value.write(&v).unwrap();
                blr.write(&b).unwrap();
            }
            Param::Boolean(b) => {
                if *b {
                    value.write(&[1, 0, 0, 0]).unwrap();
                } else {
                    value.write(&[0, 0, 0, 0]).unwrap();
                }
                blr.write(&[23]).unwrap();
            }
        }
        (value, blr, isnull)
    }
}

/// A hora local do instante, naquele fuso, corresponde a UM so instante (e e o proprio)?
pub(crate) fn local_time_is_unique(dt: &chrono::DateTime<chrono_tz::Tz>) -> bool {
    use chrono::TimeZone;
    match dt.timezone().from_local_datetime(&dt.naive_local()) {
        chrono::LocalResult::Single(only) => only == *dt,
        _ => false,
    }
}

/// Texto do instante local com o nome do fuso, no formato que o Firebird le (fracao em 1/10000 s).
pub(crate) fn timestamp_tz_text(dt: &chrono::DateTime<chrono_tz::Tz>) -> String {
    use chrono::Timelike;
    format!(
        "{}.{:04} {}",
        dt.naive_local().format("%Y-%m-%d %H:%M:%S"),
        dt.nanosecond() / 100_000,
        dt.timezone().name()
    )
}

macro_rules! to_sql_param(
    ($t:ty) => (
        impl ToSqlParam for $t {
            #[inline]
            fn to_value_blr_isnull(&self) -> (Vec<u8>, Vec<u8>, bool) {
                Param::from(*self).to_value_blr_isnull()
            }
            #[inline]
            fn validate(&self) -> Result<(), super::error::Error> {
                Param::from(*self).validate()
            }
        }
    )
);

to_sql_param!(&str);
to_sql_param!(i16);
to_sql_param!(i32);
to_sql_param!(i64);
to_sql_param!(i128);
to_sql_param!(chrono::NaiveTime);
to_sql_param!(chrono::NaiveDate);
to_sql_param!(chrono::NaiveDateTime);
to_sql_param!(f32);
to_sql_param!(f64);
to_sql_param!(&[u8]);
to_sql_param!(chrono::DateTime<chrono_tz::Tz>);
to_sql_param!(Decimal);
to_sql_param!(bool);

/// Quem guarda o valor nao precisa emprestar uma fatia dele para passar como parametro.
macro_rules! to_sql_param_as(
    ($t:ty, $as:ident) => (
        impl ToSqlParam for $t {
            fn to_value_blr_isnull(&self) -> (Vec<u8>, Vec<u8>, bool) {
                self.$as().to_value_blr_isnull()
            }
            fn validate(&self) -> Result<(), super::error::Error> {
                self.$as().validate()
            }
        }
    )
);

to_sql_param_as!(String, as_str);
to_sql_param_as!(Vec<u8>, as_slice);

impl<T: ToSqlParam> ToSqlParam for &T {
    fn to_value_blr_isnull(&self) -> (Vec<u8>, Vec<u8>, bool) {
        (**self).to_value_blr_isnull()
    }
    fn validate(&self) -> Result<(), super::error::Error> {
        (**self).validate()
    }
}

/// `None` e NULL.
impl<T: ToSqlParam> ToSqlParam for Option<T> {
    fn to_value_blr_isnull(&self) -> (Vec<u8>, Vec<u8>, bool) {
        match self {
            Some(value) => value.to_value_blr_isnull(),
            None => Param::Null.to_value_blr_isnull(),
        }
    }
    fn validate(&self) -> Result<(), super::error::Error> {
        self.as_ref().map_or(Ok(()), T::validate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Valores com dono, emprestados e opcionais vao para o fio iguais aos basicos, e a
    /// conferencia de tamanho vale para eles.
    #[test]
    fn owned_borrowed_and_optional_values_are_bound_like_the_basic_ones() {
        let same = |a: &dyn ToSqlParam, b: &dyn ToSqlParam| a.to_value_blr_isnull() == b.to_value_blr_isnull();
        let (text, bytes) = (String::from("ma\u{e7}\u{e3}"), vec![0u8, 255, 7]);
        assert!(same(&text, &"ma\u{e7}\u{e3}") && same(&&text, &text) && same(&Some(&text), &text));
        assert!(same(&bytes, &&[0u8, 255, 7][..]) && same(&Some(bytes.clone()), &bytes));
        assert!(same(&Some(5i32), &5i32) && same(&&5i32, &5i32));
        assert!(same(&None::<String>, &Param::Null) && same(&None::<i32>, &Param::Null));
        let long = "x".repeat(MAX_TEXT_PARAM + 1);
        assert!(long.validate().is_err() && (&long).validate().is_err() && Some(long).validate().is_err());
        assert!(None::<String>.validate().is_ok());
    }

    #[test]
    fn text_longer_than_the_16_bit_blr_is_refused_before_building_the_packet() {
        assert!(Param::Text("a".repeat(65535)).validate().is_ok());
        let error = Param::Text("a".repeat(65536)).validate().unwrap_err();
        assert!(matches!(error, super::super::error::Error::ParamError(_)));
        assert!(Param::Blob(vec![0; 100_000]).validate().is_ok());
        assert!(Param::Long(1).validate().is_ok());
    }

    #[test]
    fn ambiguous_local_time_in_a_zone_is_refused_and_unambiguous_is_accepted() {
        let tz: chrono_tz::Tz = "America/New_York".parse().unwrap();
        // 2025-11-02 01:30 ocorre duas vezes em Nova York (volta do horario de verao)
        let first = tz.with_ymd_and_hms(2025, 11, 2, 1, 30, 0).earliest().unwrap();
        let second = tz.with_ymd_and_hms(2025, 11, 2, 1, 30, 0).latest().unwrap();
        assert_ne!(first, second);
        for dt in [first, second] {
            let error = Param::TimeStampTZ(dt).validate().unwrap_err();
            assert!(matches!(error, super::super::error::Error::ParamError(_)));
        }
        // fora da sobreposicao, ok; em UTC nunca e ambiguo
        let fine = tz.with_ymd_and_hms(2025, 11, 2, 12, 0, 0).unwrap();
        assert!(Param::TimeStampTZ(fine).validate().is_ok());
        assert!(Param::TimeStampTZ(first.with_timezone(&chrono_tz::UTC)).validate().is_ok());
    }

    #[test]
    fn timestamp_with_time_zone_is_sent_as_text_with_the_zone_name() {
        let tz: chrono_tz::Tz = "America/Sao_Paulo".parse().unwrap();
        let dt = tz.with_ymd_and_hms(2025, 12, 1, 10, 5, 7).unwrap();
        assert_eq!(timestamp_tz_text(&dt), "2025-12-01 10:05:07.0000 America/Sao_Paulo");
        let (value, blr, null) = Param::TimeStampTZ(dt).to_value_blr_isnull();
        assert!(!null);
        let text = "2025-12-01 10:05:07.0000 America/Sao_Paulo";
        assert_eq!(&blr[..1], &[14]);
        assert_eq!(u16::from_le_bytes([blr[1], blr[2]]) as usize, text.len());
        assert!(value.starts_with(text.as_bytes()));
        assert_eq!(value.len() % 4, 0);
    }
}
