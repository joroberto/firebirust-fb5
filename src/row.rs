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
use super::cellvalue::{CellValue, CellValueToVal};
use super::error::{Error, ValueError};
use std::collections::VecDeque;
use std::result::Result;

pub struct Rows {
    rows: VecDeque<Vec<CellValue>>,
}

impl Rows {
    pub(crate) fn new(rows: VecDeque<Vec<CellValue>>) -> Rows {
        Rows { rows }
    }

    pub fn mapped<F, B>(self, f: F) -> MappedRows<F>
    where
        F: FnMut(&Row) -> Result<B, Error>,
    {
        MappedRows { rows: self, map: f }
    }
}

impl Iterator for Rows {
    type Item = Row;

    fn next(&mut self) -> Option<Row> {
        match self.rows.pop_front() {
            Some(row) => Some(Row::new(row)),
            None => None,
        }
    }
}

pub struct Row {
    row: Vec<CellValue>,
}

impl Row {
    pub(crate) fn new(row: Vec<CellValue>) -> Row {
        Row { row }
    }

    pub fn get<T>(&self, idx: usize) -> Result<T, Error>
    where
        CellValue: CellValueToVal<T>,
    {
        if let Some(cell_value) = self.row.get(idx) {
            cell_value.to_val_ref()
        } else {
            Err(Error::ValueError(ValueError::new(
                "This index doesn't exists",
            )))
        }
    }

    pub fn cells(&self) -> &[CellValue] {
        &self.row
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tipo de fora do driver que implementa so `to_val`, como o trait publico sempre pediu.
    struct Shouted(String);
    impl CellValueToVal<Shouted> for CellValue {
        fn to_val(self) -> Result<Shouted, Error> {
            let text: String = self.to_val()?;
            Ok(Shouted(text.to_uppercase()))
        }
    }

    #[test]
    fn get_returns_the_same_values_as_to_val_and_can_be_repeated() {
        let cells = vec![
            CellValue::Varying("aé".into()),
            CellValue::Text("b".into()),
            CellValue::BlobText(vec![b'x', 0xff]), // UTF-8 invalido: conversao com perda, como sempre
            CellValue::BlobBinary(vec![1, 2, 3]),
            CellValue::Null,
            CellValue::Long(7),
        ];
        let row = Row { row: cells.clone() };
        for _ in 0..2 {
            for (i, cell) in cells.iter().enumerate() {
                let direct: Result<String, Error> = cell.clone().to_val();
                assert_eq!(row.get::<String>(i).ok(), direct.ok(), "{i}");
                let direct: Result<Option<String>, Error> = cell.clone().to_val();
                assert_eq!(row.get::<Option<String>>(i).ok(), direct.ok(), "{i}");
                let direct: Result<Vec<u8>, Error> = cell.clone().to_val();
                assert_eq!(row.get::<Vec<u8>>(i).ok(), direct.ok(), "{i}");
                let direct: Result<i64, Error> = cell.clone().to_val();
                assert_eq!(row.get::<i64>(i).ok(), direct.ok(), "{i}");
            }
        }
        assert_eq!(row.get::<String>(2).unwrap(), "x\u{fffd}");
        assert_eq!(row.get::<Shouted>(0).unwrap().0, "AÉ");
        assert!(row.get::<Option<Shouted>>(4).unwrap().is_none());
        assert!(row.get::<i32>(6).is_err());
        // Emprestado, sem consumir a celula.
        let borrowed: Vec<u8> = cells[3].to_val_ref().unwrap();
        assert_eq!(borrowed, [1, 2, 3]);
        let borrowed: Option<String> = cells[4].to_val_ref().unwrap();
        assert_eq!(borrowed, None);
    }
}

pub struct MappedRows<F> {
    rows: Rows,
    map: F,
}

impl<T, F> Iterator for MappedRows<F>
where
    F: FnMut(&Row) -> Result<T, Error>,
{
    type Item = Result<T, Error>;

    fn next(&mut self) -> Option<Result<T, Error>> {
        let map = &mut self.map;
        let row = self.rows.next();
        match row {
            Some(r) => Some(map(&r)),
            None => None,
        }
    }
}
