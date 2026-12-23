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
use super::cellvalue::CellValue;
use super::decfloat;
use super::error::ValueError;
use super::*;

/// Charset (byte baixo do subtipo de uma coluna de texto) dos bytes sem conversao.
const CHARSET_OCTETS: i32 = 1;

pub(crate) struct XSQLVar {
    pub sqltype: u32,
    pub sqlscale: i32,
    pub sqlsubtype: i32,
    pub sqllen: i32,
    pub null_ok: bool,
    pub fieldname: String,
    pub relname: String,
    pub ownname: String,
    pub aliasname: String,
}

impl XSQLVar {
    pub fn new() -> XSQLVar {
        XSQLVar {
            sqltype: 0,
            sqlscale: 0,
            sqlsubtype: 0,
            sqllen: 0,
            null_ok: false,
            fieldname: "".to_string(),
            relname: "".to_string(),
            ownname: "".to_string(),
            aliasname: "".to_string(),
        }
    }
    /// Tipos que o driver sabe ler (io_length e value) e escrever (BLR) no fetch.
    pub fn is_supported_type(&self) -> bool {
        matches!(
            self.sqltype,
            SQL_TYPE_TEXT
                | SQL_TYPE_VARYING
                | SQL_TYPE_SHORT
                | SQL_TYPE_LONG
                | SQL_TYPE_FLOAT
                | SQL_TYPE_TIME
                | SQL_TYPE_DATE
                | SQL_TYPE_DOUBLE
                | SQL_TYPE_D_FLOAT
                | SQL_TYPE_TIMESTAMP
                | SQL_TYPE_BLOB
                | SQL_TYPE_ARRAY
                | SQL_TYPE_QUAD
                | SQL_TYPE_INT64
                | SQL_TYPE_INT128
                | SQL_TYPE_TIMESTAMP_TZ
                | SQL_TYPE_TIME_TZ
                | SQL_TYPE_TIMESTAMP_TZ_EX
                | SQL_TYPE_TIME_TZ_EX
                | SQL_TYPE_DEC64
                | SQL_TYPE_DEC128
                | SQL_TYPE_DEC_FIXED
                | SQL_TYPE_BOOLEAN
                | SQL_TYPE_NULL
        )
    }

    pub fn io_length(&self) -> isize {
        match self.sqltype {
            SQL_TYPE_TEXT => self.sqllen as isize,
            SQL_TYPE_VARYING => -1,
            SQL_TYPE_SHORT | SQL_TYPE_LONG | SQL_TYPE_FLOAT | SQL_TYPE_TIME | SQL_TYPE_DATE => 4,
            SQL_TYPE_DOUBLE | SQL_TYPE_D_FLOAT | SQL_TYPE_TIMESTAMP | SQL_TYPE_BLOB
            | SQL_TYPE_ARRAY | SQL_TYPE_QUAD | SQL_TYPE_INT64 | SQL_TYPE_TIME_TZ
            | SQL_TYPE_TIME_TZ_EX | SQL_TYPE_DEC64 => 8,
            SQL_TYPE_TIMESTAMP_TZ | SQL_TYPE_TIMESTAMP_TZ_EX => 12,
            SQL_TYPE_INT128 | SQL_TYPE_DEC128 | SQL_TYPE_DEC_FIXED => 16,
            SQL_TYPE_BOOLEAN => 1,
            // SQL_TYPE_NULL nao ocupa nada; tipo desconhecido nao chega aqui: o describe o
            // recusa (`is_supported_type`).
            _ => 0,
        }
    }

    /// Celula de uma coluna BLOB com o conteudo (ou, enquanto nao foi lido, com o id).
    pub(crate) fn blob_cell(&self, bytes: Vec<u8>) -> CellValue {
        if self.sqlsubtype == 1 {
            CellValue::BlobText(bytes)
        } else {
            CellValue::BlobBinary(bytes)
        }
    }

    pub fn value(&self, raw_value: &[u8]) -> Result<CellValue, ValueError> {
        // Tamanho fixo do tipo conferido antes de ler: valor curto vindo do fio e erro, nunca panic.
        let want = self.io_length();
        if self.sqltype != SQL_TYPE_TEXT && want > 0 && raw_value.len() != want as usize {
            return Err(ValueError::new(&format!(
                "tamanho do valor ({}) diferente do esperado ({}) para o tipo {}",
                raw_value.len(),
                want,
                self.sqltype
            )));
        }
        match self.sqltype {
            // CHARACTER SET OCTETS (BINARY, VARBINARY): bytes, que nao passam por texto sem perda
            SQL_TYPE_TEXT | SQL_TYPE_VARYING if self.sqlsubtype & 0xff == CHARSET_OCTETS => {
                Ok(CellValue::BlobBinary(raw_value.to_vec()))
            }
            SQL_TYPE_TEXT => Ok(CellValue::Text(utils::bytes_to_rtrim_str(raw_value))),
            SQL_TYPE_VARYING => Ok(CellValue::Varying(utils::bytes_to_str(raw_value))),
            // NUMERIC/DECIMAL (escala != 0) em qualquer largura: valor * 10^escala, conversao
            // verificada (nunca truncada); escala 0 devolve o inteiro.
            SQL_TYPE_SHORT => {
                let v = utils::bytes_to_bint32(raw_value) as i16;
                if self.sqlscale != 0 {
                    Ok(CellValue::Decimal(decfloat::decimal_from_scaled(v as i128, self.sqlscale)?))
                } else {
                    Ok(CellValue::Short(v))
                }
            }
            SQL_TYPE_LONG => {
                let v = utils::bytes_to_bint32(raw_value);
                if self.sqlscale != 0 {
                    Ok(CellValue::Decimal(decfloat::decimal_from_scaled(v as i128, self.sqlscale)?))
                } else {
                    Ok(CellValue::Long(v))
                }
            }
            SQL_TYPE_INT64 => {
                let v = utils::bytes_to_bint64(raw_value);
                if self.sqlscale != 0 {
                    Ok(CellValue::Decimal(decfloat::decimal_from_scaled(v as i128, self.sqlscale)?))
                } else {
                    Ok(CellValue::Int64(v))
                }
            }
            SQL_TYPE_INT128 => {
                // 16 bytes big-endian (antes, com escala, lia so 8 e multiplicava pela escala).
                let v = utils::bytes_to_bint128(raw_value);
                if self.sqlscale != 0 {
                    Ok(CellValue::Decimal(decfloat::decimal_from_scaled(v, self.sqlscale)?))
                } else {
                    Ok(CellValue::Int128(v))
                }
            }
            SQL_TYPE_DATE => Ok(CellValue::Date(utils::bytes_to_naive_date(raw_value)?)),
            SQL_TYPE_TIME => Ok(CellValue::Time(utils::bytes_to_naive_time(raw_value)?)),
            SQL_TYPE_TIMESTAMP => Ok(CellValue::TimeStamp(utils::bytes_to_naive_date_time(raw_value)?)),
            SQL_TYPE_TIME_TZ | SQL_TYPE_TIME_TZ_EX => Ok(CellValue::TimeTz(utils::bytes_to_time_tz(raw_value)?)),
            SQL_TYPE_TIMESTAMP_TZ | SQL_TYPE_TIMESTAMP_TZ_EX => {
                Ok(CellValue::TimeStampTz(utils::bytes_to_date_time_tz(raw_value)?))
            }
            SQL_TYPE_FLOAT => Ok(CellValue::Float(utils::bytes_to_f32(raw_value))),
            SQL_TYPE_DOUBLE => Ok(CellValue::Double(utils::bytes_to_f64(raw_value))),
            SQL_TYPE_BOOLEAN => Ok(CellValue::Boolean(raw_value.first().is_some_and(|b| *b != 0))),
            SQL_TYPE_BLOB => Ok(self.blob_cell(raw_value.to_vec())),
            SQL_TYPE_NULL => Ok(CellValue::Null),
            SQL_TYPE_DEC_FIXED => Ok(CellValue::Decimal(decfloat::decimal_fixed_to_decimal(
                raw_value,
                self.sqlscale,
            )?)),
            SQL_TYPE_DEC64 => Ok(CellValue::Decimal(decfloat::decimal64_to_decimal(
                raw_value,
            )?)),
            SQL_TYPE_DEC128 => Ok(CellValue::Decimal(decfloat::decimal128_to_decimal(
                raw_value,
            )?)),
            _ => Err(ValueError::new(&format!(
                "can't parse result value:{}",
                self.sqltype
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(sqltype: u32, scale: i32) -> XSQLVar {
        let mut x = XSQLVar::new();
        x.sqltype = sqltype;
        x.sqlscale = scale;
        x.sqllen = 8;
        x
    }

    /// Bytes nao sao texto: `C3 A9` e `E9` virariam o mesmo "é", e o espaco do fim sumiria.
    #[test]
    fn octets_come_back_as_the_same_bytes() {
        for (sqltype, bytes) in [
            (SQL_TYPE_TEXT, &[0xe9, 0, b' '][..]),
            (SQL_TYPE_TEXT, &[0xc3, 0xa9, b' ']),
            (SQL_TYPE_VARYING, b"ab "),
            (SQL_TYPE_VARYING, b""),
        ] {
            let octets = XSQLVar { sqlsubtype: 1, sqllen: 3, ..column(sqltype, 0) };
            assert_eq!(octets.value(bytes).unwrap(), CellValue::BlobBinary(bytes.to_vec()));
        }
    }

    /// Tamanho no fio de cada tipo: `CHAR` e o declarado; -1 = vem com o proprio tamanho.
    #[test]
    fn io_length_of_every_type() {
        let mut expected = std::collections::BTreeMap::new();
        for (types, length) in [
            (vec![SQL_TYPE_TEXT], 37),
            (vec![SQL_TYPE_VARYING], -1),
            (vec![SQL_TYPE_SHORT, SQL_TYPE_LONG, SQL_TYPE_FLOAT, SQL_TYPE_TIME, SQL_TYPE_DATE], 4),
            (vec![SQL_TYPE_DOUBLE, SQL_TYPE_D_FLOAT, SQL_TYPE_TIMESTAMP, SQL_TYPE_BLOB, SQL_TYPE_ARRAY], 8),
            (vec![SQL_TYPE_QUAD, SQL_TYPE_INT64, SQL_TYPE_TIME_TZ, SQL_TYPE_TIME_TZ_EX, SQL_TYPE_DEC64], 8),
            (vec![SQL_TYPE_TIMESTAMP_TZ, SQL_TYPE_TIMESTAMP_TZ_EX], 12),
            (vec![SQL_TYPE_INT128, SQL_TYPE_DEC128, SQL_TYPE_DEC_FIXED], 16),
            (vec![SQL_TYPE_BOOLEAN], 1),
            (vec![SQL_TYPE_NULL], 0),
        ] {
            expected.extend(types.into_iter().map(|t| (t, length)));
        }
        for sqltype in 0..=33_000 {
            let mut x = column(sqltype, 0);
            x.sqllen = 37;
            assert_eq!(x.is_supported_type(), expected.contains_key(&sqltype), "{sqltype}");
            assert_eq!(x.io_length(), expected.get(&sqltype).copied().unwrap_or(0), "{sqltype}");
        }
    }

    #[test]
    fn numeric_values_are_exact_for_every_width() {
        // SMALLINT/INTEGER/BIGINT com escala negativa
        assert_eq!(
            column(SQL_TYPE_SHORT, -2).value(&12345i32.to_be_bytes()).unwrap(),
            CellValue::Decimal(rust_decimal::Decimal::new(12345, 2))
        );
        assert_eq!(
            column(SQL_TYPE_LONG, -3).value(&(-5i32).to_be_bytes()).unwrap(),
            CellValue::Decimal(rust_decimal::Decimal::new(-5, 3))
        );
        assert_eq!(
            column(SQL_TYPE_INT64, -2).value(&(10i64.pow(15)).to_be_bytes()).unwrap().clone(),
            CellValue::Decimal(rust_decimal::Decimal::new(10i64.pow(15), 2))
        );
        // escala positiva: valor * 10^escala
        assert_eq!(
            column(SQL_TYPE_INT64, 3).value(&7i64.to_be_bytes()).unwrap(),
            CellValue::Decimal(rust_decimal::Decimal::from(7000))
        );
        // sem escala continua inteiro
        assert_eq!(column(SQL_TYPE_INT64, 0).value(&9i64.to_be_bytes()).unwrap(), CellValue::Int64(9));
    }

    #[test]
    fn int128_with_scale_reads_all_sixteen_bytes() {
        // valor com bits nos 8 bytes ALTOS: o leitor antigo (so 8 bytes) errava
        let big: i128 = (1i128 << 70) + 12345;
        let got = column(SQL_TYPE_INT128, -2).value(&big.to_be_bytes()).unwrap();
        let want = rust_decimal::Decimal::from_i128_with_scale(big, 2);
        assert_eq!(got, CellValue::Decimal(want));
        assert_eq!(
            column(SQL_TYPE_INT128, 0).value(&big.to_be_bytes()).unwrap(),
            CellValue::Int128(big)
        );
        // NUMERIC(38) que nao cabe no Decimal: erro, nao truncamento
        assert!(column(SQL_TYPE_INT128, -2).value(&i128::MAX.to_be_bytes()).is_err());
    }

    #[test]
    fn short_or_corrupt_raw_values_are_errors_not_panics() {
        assert!(column(SQL_TYPE_LONG, 0).value(&[1, 2]).is_err());
        assert!(column(SQL_TYPE_INT128, 0).value(&[0u8; 8]).is_err());
        assert!(column(SQL_TYPE_DEC128, 0).value(&[0u8; 8]).is_err());
        assert!(column(SQL_TYPE_DEC64, 0).value(&[0u8; 16]).is_err());
        assert!(column(SQL_TYPE_TIMESTAMP, 0).value(&[0u8; 4]).is_err());
        // data fora da faixa do calendario
        assert!(column(SQL_TYPE_DATE, 0).value(&i32::MAX.to_be_bytes()).is_err());
        // hora alem de 24h
        assert!(column(SQL_TYPE_TIME, 0).value(&u32::MAX.to_be_bytes()).is_err());
        // fuso com id desconhecido
        let mut tz = vec![0u8; 12];
        tz[8] = 0x12;
        tz[9] = 0x34;
        tz[10] = 0x12;
        tz[11] = 0x34;
        assert!(column(SQL_TYPE_TIMESTAMP_TZ, 0).value(&tz).is_err());
        // SQL_TYPE_NULL vira Null
        assert_eq!(column(SQL_TYPE_NULL, 0).value(&[]).unwrap(), CellValue::Null);
    }

    #[test]
    fn valid_date_time_and_zone_still_decode() {
        // 2024-02-29 = dia 60 mais 678882... usa o proprio conversor inverso do driver
        let date = utils::convert_date(2024, 2, 29);
        let time = utils::convert_time(13, 45, 30, 0);
        let mut ts = date.to_vec();
        ts.extend(&time);
        let want = chrono::NaiveDate::from_ymd_opt(2024, 2, 29)
            .unwrap()
            .and_hms_opt(13, 45, 30)
            .unwrap();
        assert_eq!(column(SQL_TYPE_TIMESTAMP, 0).value(&ts).unwrap(), CellValue::TimeStamp(want));
        // sem fuso (id 0) = UTC
        let mut tz = ts.clone();
        tz.extend([0u8; 4]);
        match column(SQL_TYPE_TIMESTAMP_TZ, 0).value(&tz).unwrap() {
            CellValue::TimeStampTz(v) => assert_eq!(v.naive_local(), want),
            other => panic!("{other:?}"),
        }
    }
}
