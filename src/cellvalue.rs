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

use super::error::{Error, ValueError};
use chrono;
use chrono_tz;
use rust_decimal;
use std::result::Result;

#[derive(PartialEq, Debug, Clone)]
pub enum CellValue {
    Null,
    Text(String),
    Varying(String),
    Short(i16),
    Long(i32),
    Float(f32),
    Time(chrono::NaiveTime),
    Date(chrono::NaiveDate),
    Double(f64),
    TimeStamp(chrono::NaiveDateTime),
    BlobBinary(Vec<u8>),
    BlobText(Vec<u8>),
    Int64(i64),
    Int128(i128),
    TimeStampTz(chrono::DateTime<chrono_tz::Tz>),
    TimeTz((chrono::NaiveTime, chrono_tz::Tz)),
    Decimal(rust_decimal::Decimal),
    Boolean(bool),
}

pub trait CellValueToVal<T> {
    fn to_val(self) -> Result<T, Error>
    where
        Self: std::marker::Sized;

    /// O mesmo valor de `to_val`, sem consumir a celula (`Row::get`). O padrao copia a celula
    /// inteira; texto e binario tem versao propria, que copia so o conteudo devolvido.
    fn to_val_ref(&self) -> Result<T, Error>
    where
        Self: std::marker::Sized + Clone,
    {
        self.clone().to_val()
    }
}

impl<T> CellValueToVal<Option<T>> for CellValue
where
    CellValue: CellValueToVal<T>,
{
    fn to_val(self) -> Result<Option<T>, Error> {
        match self {
            CellValue::Null => Ok(None),
            _ => Ok(Some(self.to_val()?)),
        }
    }

    fn to_val_ref(&self) -> Result<Option<T>, Error> {
        match self {
            CellValue::Null => Ok(None),
            _ => Ok(Some(self.to_val_ref()?)),
        }
    }
}

impl CellValueToVal<String> for CellValue {
    fn to_val(self) -> Result<String, Error> {
        match self {
            CellValue::Text(v) | CellValue::Varying(v) => Ok(v),
            CellValue::BlobBinary(v) | CellValue::BlobText(v) => Ok(String::from_utf8(v)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())),
            _ => Err(Error::ValueError(ValueError::new("Can't convert string"))),
        }
    }

    fn to_val_ref(&self) -> Result<String, Error> {
        match self {
            CellValue::Text(v) | CellValue::Varying(v) => Ok(v.clone()),
            CellValue::BlobBinary(v) | CellValue::BlobText(v) => {
                Ok(String::from_utf8_lossy(v).into_owned())
            }
            _ => Err(Error::ValueError(ValueError::new("Can't convert string"))),
        }
    }
}

impl CellValueToVal<i64> for CellValue {
    fn to_val(self) -> Result<i64, Error> {
        use rust_decimal::prelude::ToPrimitive;
        match self {
            CellValue::Short(v) => Ok(v.into()),
            CellValue::Long(v) => Ok(v.into()),
            CellValue::Int64(v) => Ok(v),
            CellValue::Int128(v) => i64::try_from(v)
                .map_err(|_| Error::ValueError(ValueError::new("INT128 fora da faixa de i64"))),
            CellValue::Decimal(v) => v.to_i64().ok_or_else(|| {
                Error::ValueError(ValueError::new("Can't convert decimal to i64"))
            }),
            _ => Err(Error::ValueError(ValueError::new("Can't convert to int"))),
        }
    }
}

impl CellValueToVal<i32> for CellValue {
    fn to_val(self) -> Result<i32, Error> {
        let wide = CellValueToVal::<i64>::to_val(self)?;
        i32::try_from(wide)
            .map_err(|_| Error::ValueError(ValueError::new("valor fora da faixa de i32")))
    }
}

impl CellValueToVal<i16> for CellValue {
    fn to_val(self) -> Result<i16, Error> {
        let wide = CellValueToVal::<i64>::to_val(self)?;
        i16::try_from(wide)
            .map_err(|_| Error::ValueError(ValueError::new("valor fora da faixa de i16")))
    }
}

impl CellValueToVal<i128> for CellValue {
    fn to_val(self) -> Result<i128, Error> {
        match self {
            CellValue::Int128(v) => Ok(v),
            other => CellValueToVal::<i64>::to_val(other).map(i128::from),
        }
    }
}

impl CellValueToVal<f64> for CellValue {
    fn to_val(self) -> Result<f64, Error> {
        use rust_decimal::prelude::ToPrimitive;
        match self {
            CellValue::Double(v) => Ok(v),
            CellValue::Float(v) => Ok(v as f64),
            CellValue::Decimal(v) => v.to_f64().ok_or_else(|| {
                Error::ValueError(ValueError::new("Can't convert decimal to f64"))
            }),
            CellValue::Short(v) => Ok(v as f64),
            CellValue::Long(v) => Ok(v as f64),
            CellValue::Int64(v) => Ok(v as f64),
            _ => Err(Error::ValueError(ValueError::new("Can't convert to f64"))),
        }
    }
}

impl CellValueToVal<f32> for CellValue {
    fn to_val(self) -> Result<f32, Error> {
        use rust_decimal::prelude::ToPrimitive;
        match self {
            CellValue::Float(v) => Ok(v),
            CellValue::Double(v) => Ok(v as f32),
            CellValue::Decimal(v) => v.to_f32().ok_or_else(|| {
                Error::ValueError(ValueError::new("Can't convert decimal to f32"))
            }),
            CellValue::Short(v) => Ok(v as f32),
            CellValue::Long(v) => Ok(v as f32),
            CellValue::Int64(v) => Ok(v as f32),
            _ => Err(Error::ValueError(ValueError::new("Can't convert to f32"))),
        }
    }
}

impl CellValueToVal<Vec<u8>> for CellValue {
    fn to_val(self) -> Result<Vec<u8>, Error> {
        match self {
            CellValue::BlobBinary(v) | CellValue::BlobText(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new("Can't convert binary"))),
        }
    }

    fn to_val_ref(&self) -> Result<Vec<u8>, Error> {
        match self {
            CellValue::BlobBinary(v) | CellValue::BlobText(v) => Ok(v.clone()),
            _ => Err(Error::ValueError(ValueError::new("Can't convert binary"))),
        }
    }
}

impl CellValueToVal<bool> for CellValue {
    fn to_val(self) -> Result<bool, Error> {
        match self {
            CellValue::Boolean(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new("Can't convert bool"))),
        }
    }
}

impl CellValueToVal<chrono::NaiveTime> for CellValue {
    fn to_val(self) -> Result<chrono::NaiveTime, Error> {
        match self {
            CellValue::Time(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new("Can't convert time"))),
        }
    }
}

impl CellValueToVal<chrono::NaiveDate> for CellValue {
    fn to_val(self) -> Result<chrono::NaiveDate, Error> {
        match self {
            CellValue::Date(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new("Can't convert date"))),
        }
    }
}

impl CellValueToVal<chrono::NaiveDateTime> for CellValue {
    fn to_val(self) -> Result<chrono::NaiveDateTime, Error> {
        match self {
            CellValue::TimeStamp(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new(
                "Can't convert timestamp",
            ))),
        }
    }
}

impl CellValueToVal<rust_decimal::Decimal> for CellValue {
    fn to_val(self) -> Result<rust_decimal::Decimal, Error> {
        match self {
            CellValue::Decimal(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new("Can't convert decimal"))),
        }
    }
}

impl CellValueToVal<(chrono::NaiveTime, chrono_tz::Tz)> for CellValue {
    fn to_val(self) -> Result<(chrono::NaiveTime, chrono_tz::Tz), Error> {
        match self {
            CellValue::TimeTz(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new(
                "Can't convert time with time zone",
            ))),
        }
    }
}

impl CellValueToVal<chrono::DateTime<chrono_tz::Tz>> for CellValue {
    fn to_val(self) -> Result<chrono::DateTime<chrono_tz::Tz>, Error> {
        match self {
            CellValue::TimeStampTz(v) => Ok(v),
            _ => Err(Error::ValueError(ValueError::new(
                "Can't convert timestamp with time zone",
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrowing_is_checked_not_truncated() {
        assert_eq!(CellValue::Long(70_000).to_val().map(|v: i32| v).unwrap(), 70_000);
        assert!(matches!(CellValueToVal::<i16>::to_val(CellValue::Long(70_000)), Err(Error::ValueError(_))));
        assert!(matches!(CellValueToVal::<i32>::to_val(CellValue::Int64(1 << 40)), Err(Error::ValueError(_))));
        assert!(matches!(CellValueToVal::<i64>::to_val(CellValue::Int128(1i128 << 70)), Err(Error::ValueError(_))));
        assert_eq!(CellValueToVal::<i16>::to_val(CellValue::Long(-5)).unwrap(), -5);
        assert_eq!(CellValueToVal::<i64>::to_val(CellValue::Int128(-9)).unwrap(), -9);
        assert_eq!(CellValueToVal::<i128>::to_val(CellValue::Int128(1i128 << 70)).unwrap(), 1i128 << 70);
        assert_eq!(CellValueToVal::<i128>::to_val(CellValue::Short(3)).unwrap(), 3);
    }
}
