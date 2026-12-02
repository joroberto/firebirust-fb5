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
use super::Connection;
use super::Error;
use super::cellvalue::CellValue;
use super::param::ToSqlParam;
use super::params::Params;
use super::row::{MappedRows, Row, Rows};
use super::xsqlvar::XSQLVar;
use super::*;

use maplit::hashmap;
use std::collections::VecDeque;

const DSQL_CLOSE: i32 = 1;
const DSQL_DROP: i32 = 2;

/// Column metadata information (DB-API 2.0 style description)
#[derive(Debug, Clone)]
pub struct ColumnInfo {
    /// Column name (alias if available, otherwise field name)
    pub name: String,
    /// SQL type code
    pub type_code: u32,
    /// Display size (for character types)
    pub display_size: Option<i32>,
    /// Internal storage size in bytes
    pub internal_size: i32,
    /// Numeric precision (for DECIMAL/NUMERIC types)
    pub precision: Option<i32>,
    /// Numeric scale (for DECIMAL/NUMERIC types)
    pub scale: i32,
    /// Whether NULL values are allowed
    pub nullable: bool,
    /// Original field name in the table
    pub field_name: String,
    /// Table name (relation name)
    pub table_name: String,
    /// Owner name
    pub owner_name: String,
}

impl ColumnInfo {
    /// Get a human-readable type name
    pub fn type_name(&self) -> &'static str {
        match self.type_code {
            super::SQL_TYPE_TEXT => "CHAR",
            super::SQL_TYPE_VARYING => "VARCHAR",
            super::SQL_TYPE_SHORT => "SMALLINT",
            super::SQL_TYPE_LONG => "INTEGER",
            super::SQL_TYPE_INT64 => "BIGINT",
            super::SQL_TYPE_INT128 => "INT128",
            super::SQL_TYPE_FLOAT => "FLOAT",
            super::SQL_TYPE_DOUBLE => "DOUBLE PRECISION",
            super::SQL_TYPE_DATE => "DATE",
            super::SQL_TYPE_TIME => "TIME",
            super::SQL_TYPE_TIMESTAMP => "TIMESTAMP",
            super::SQL_TYPE_TIME_TZ => "TIME WITH TIME ZONE",
            super::SQL_TYPE_TIMESTAMP_TZ => "TIMESTAMP WITH TIME ZONE",
            super::SQL_TYPE_BLOB => "BLOB",
            super::SQL_TYPE_BOOLEAN => "BOOLEAN",
            super::SQL_TYPE_DEC64 => "DECFLOAT(16)",
            super::SQL_TYPE_DEC128 => "DECFLOAT(34)",
            super::SQL_TYPE_DEC_FIXED => "NUMERIC",
            _ => "UNKNOWN",
        }
    }
}

/// Tipos de statement que abrem cursor: SELECT e SELECT ... FOR UPDATE (antes o FOR UPDATE caia
/// no ramo sem fetch e voltava 0 linhas sem erro).
pub(crate) fn opens_cursor(stmt_type: u32) -> bool {
    stmt_type == ISC_INFO_SQL_STMT_SELECT || stmt_type == ISC_INFO_SQL_STMT_SELECT_FOR_UPD
}

/// SELECT puro: so le, sem travar linhas. O resto (inclusive FOR UPDATE) conta como trabalho pendente.
pub(crate) fn is_pure_select(stmt_type: u32) -> bool {
    stmt_type == ISC_INFO_SQL_STMT_SELECT
}

/// EXECUTE PROCEDURE com colunas de saida (inclui DML ... RETURNING): resposta de uma linha.
pub(crate) fn returns_singleton(stmt_type: u32, output_columns: usize) -> bool {
    stmt_type == ISC_INFO_SQL_STMT_EXEC_PROCEDURE && output_columns > 0
}

/// Autocommit so vale na transacao padrao da conexao; dentro de transacao explicita o
/// statement nunca confirma sozinho (quem decide e o `commit` da transacao).
pub(crate) fn should_autocommit(autocommit: bool, explicit: Option<i32>) -> bool {
    autocommit && explicit.is_none()
}

pub struct Statement<'conn> {
    conn: &'conn Connection,
    /// Transacao explicita do statement; `None` = a padrao da conexao (aberta sob demanda).
    explicit_trans: Option<i32>,
    pub(crate) stmt_handle: i32,
    stmt_type: u32,
    pub(crate) xsqlda: Vec<XSQLVar>,
    autocommit: bool,
    params: Vec<(Vec<u8>, Vec<u8>, bool)>,
    /// Linhas afetadas/lidas pela ultima execucao; `None` = o servidor nao informou.
    last_affected: Option<usize>,
}

impl Statement<'_> {
    pub(super) fn new(
        conn: &Connection,
        trans: Option<i32>,
        stmt_handle: i32,
        stmt_type: u32,
        xsqlda: Vec<XSQLVar>,
        autocommit: bool,
    ) -> Statement<'_> {
        Statement {
            conn,
            explicit_trans: trans,
            stmt_handle,
            stmt_type,
            xsqlda,
            autocommit,
            params: Vec::new(),
            last_affected: Some(0),
        }
    }

    #[inline]
    pub(crate) fn bind_parameters(&mut self, params: &[&dyn ToSqlParam]) -> Result<(), Error> {
        self.params = Vec::new();
        for p in params.iter() {
            p.validate()?;
            self.params.push(p.to_value_blr_isnull());
        }
        Ok(())
    }

    pub(crate) fn reset_parameter(&mut self, _capacity: usize) -> Result<(), Error> {
        self.params = Vec::new();
        Ok(())
    }

    pub(crate) fn put_parameter<T: ToSqlParam>(&mut self, param: T) -> Result<(), Error> {
        param.validate()?;
        self.params.push(param.to_value_blr_isnull());
        Ok(())
    }

    fn fetch_records(&self, trans_handle: i32) -> Result<VecDeque<Vec<CellValue>>, Error> {
        let mut rows = VecDeque::new();
        let blr = self.calc_blr()?;

        loop {
            let (rows_segment, more_data) =
                self.conn._fetch(self.stmt_handle, &blr, &self.xsqlda)?;
            rows.extend(rows_segment);
            if !more_data {
                break;
            }
        }

        for row in rows.iter_mut() {
            for cell in row.iter_mut() {
                match cell {
                    CellValue::BlobBinary(blob_id) => {
                        // Falha de leitura do BLOB e erro do chamador: nunca vira valor vazio.
                        let blob = self.conn._get_blob_segments(&blob_id, trans_handle)?;
                        *cell = CellValue::BlobBinary(blob);
                    }
                    CellValue::BlobText(blob_id) => {
                        // Falha de leitura do BLOB e erro do chamador: nunca vira valor vazio.
                        let blob = self.conn._get_blob_segments(&blob_id, trans_handle)?;
                        *cell = CellValue::BlobText(blob);
                    }
                    _ => {}
                }
            }
        }

        Ok(rows)
    }

    fn trans(&self) -> Result<i32, Error> {
        match self.explicit_trans {
            Some(handle) => Ok(handle),
            None => self.conn.default_trans(),
        }
    }

    /// Resolve as referencias de BLOB (uma leitura por celula) dentro da transacao `trans`.
    fn resolve_blobs(&self, rows: &mut VecDeque<Vec<CellValue>>, trans: i32) -> Result<(), Error> {
        for row in rows.iter_mut() {
            for cell in row.iter_mut() {
                match cell {
                    CellValue::BlobBinary(blob_id) => {
                        // Falha de leitura do BLOB e erro do chamador: nunca vira valor vazio.
                        let blob = self.conn._get_blob_segments(blob_id, trans)?;
                        *cell = CellValue::BlobBinary(blob);
                    }
                    CellValue::BlobText(blob_id) => {
                        let blob = self.conn._get_blob_segments(blob_id, trans)?;
                        *cell = CellValue::BlobText(blob);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub fn query<P: Params>(&mut self, params: P) -> Result<Rows, Error> {
        let result = self.query_inner(params);
        // Erro num statement com autocommit: a transacao padrao nao fica aberta (desde que nao
        // haja trabalho pendente de statements sem autocommit nem snapshot mantido).
        if result.is_err() && should_autocommit(self.autocommit, self.explicit_trans) {
            self.conn.release_default_if_clean();
        }
        result
    }

    fn query_inner<P: Params>(&mut self, params: P) -> Result<Rows, Error> {
        params.__bind_in(self)?;
        let mut rows: VecDeque<Vec<CellValue>> = VecDeque::new();
        let trans = self.trans()?;
        // Tudo que nao e SELECT puro pode gravar ou travar linhas (DML, DDL, procedure, FOR UPDATE,
        // RETURNING, inclusive os que devolvem linhas): sem autocommit na transacao padrao e
        // trabalho pendente ate o commit explicito, e a limpeza automatica nao o desfaz.
        if self.explicit_trans.is_none() && !self.autocommit && !is_pure_select(self.stmt_type) {
            self.conn.mark_dirty();
        }

        if opens_cursor(self.stmt_type) {
            // Pipeline execute+fetch: sends both ops before reading responses
            let blr = self.calc_blr()?;
            let (first_batch, more_data) = self.conn._execute_and_fetch(
                trans,
                self.stmt_handle,
                self.params.as_slice(),
                &blr,
                &self.xsqlda,
            )?;
            rows.extend(first_batch);

            // Fetch remaining rows if more data available
            if more_data {
                loop {
                    let (batch, more) = self.conn._fetch(self.stmt_handle, &blr, &self.xsqlda)?;
                    rows.extend(batch);
                    if !more {
                        break;
                    }
                }
            }

            self.resolve_blobs(&mut rows, trans)?;
            self.conn._free_statement(self.stmt_handle, DSQL_CLOSE);
            self.last_affected = Some(rows.len());
            // Autocommit na transacao padrao: fim da leitura encerra a transacao.
            if should_autocommit(self.autocommit, self.explicit_trans) {
                self.conn.finish_autocommit()?;
            }
        } else if returns_singleton(self.stmt_type, self.xsqlda.len()) {
            // EXECUTE PROCEDURE com saida e DML ... RETURNING: uma linha so, por op_execute2.
            let blr = self.calc_blr()?;
            let row = self.conn._execute_singleton(
                trans,
                self.stmt_handle,
                self.params.as_slice(),
                &blr,
                &self.xsqlda,
            )?;
            if !row.is_empty() {
                rows.push_back(row);
            }
            self.resolve_blobs(&mut rows, trans)?;
            self.last_affected = Some(rows.len());
            if should_autocommit(self.autocommit, self.explicit_trans) {
                self.conn.finish_autocommit()?;
            }
        } else {
            self.last_affected = self.conn._execute_statement(
                trans,
                self.stmt_handle,
                self.stmt_type,
                self.params.as_slice(),
            )?;
            if should_autocommit(self.autocommit, self.explicit_trans) {
                self.conn.finish_autocommit()?;
            }
        }

        Ok(Rows::new(rows))
    }

    pub fn query_map<T, P, F>(&mut self, params: P, f: F) -> Result<MappedRows<F>, Error>
    where
        P: Params,
        F: FnMut(&Row) -> Result<T, Error>,
    {
        self.query(params).map(|rows| rows.mapped(f))
    }

    pub fn execute<P: Params>(&mut self, params: P) -> Result<(), Error> {
        self.query(params)?;
        Ok(())
    }

    pub fn column_count(&self) -> usize {
        self.xsqlda.len()
    }

    pub fn column_names(&self) -> Vec<&str> {
        self.xsqlda.iter().map(|x| x.aliasname.as_str()).collect()
    }

    /// Get the number of rows affected by the last execute/query operation.
    /// For SELECT statements, returns the number of rows fetched.
    /// For INSERT/UPDATE/DELETE, returns the number of affected rows.
    ///
    /// Se o servidor nao informou a contagem, devolve 0; quem precisa distinguir "nenhuma linha"
    /// de "contagem desconhecida" usa [`Statement::affected_rows`].
    pub fn rowcount(&self) -> usize {
        self.last_affected.unwrap_or(0)
    }

    /// Linhas afetadas pela ultima execucao: `Some(n)` quando o servidor informou (INSERT/UPDATE/
    /// DELETE: inseridas + alteradas + apagadas; consultas: linhas lidas), `None` quando a contagem
    /// nao veio (ausente, malformada ou erro no pedido dela).
    pub fn affected_rows(&self) -> Option<usize> {
        self.last_affected
    }

    /// Get column metadata for all columns (DB-API 2.0 style description).
    /// Returns a vector of ColumnInfo structs with detailed metadata for each column.
    pub fn description(&self) -> Vec<ColumnInfo> {
        self.xsqlda
            .iter()
            .map(|x| {
                // Calculate display size for character types
                let display_size = match x.sqltype {
                    super::SQL_TYPE_TEXT | super::SQL_TYPE_VARYING => Some(x.sqllen),
                    _ => None,
                };

                // Calculate precision for numeric types
                let precision = match x.sqltype {
                    super::SQL_TYPE_SHORT => Some(5),
                    super::SQL_TYPE_LONG => Some(10),
                    super::SQL_TYPE_INT64 => Some(19),
                    super::SQL_TYPE_INT128 => Some(38),
                    super::SQL_TYPE_DEC64 => Some(16),
                    super::SQL_TYPE_DEC128 => Some(34),
                    super::SQL_TYPE_DEC_FIXED => Some(x.sqllen),
                    _ => None,
                };

                ColumnInfo {
                    name: if x.aliasname.is_empty() {
                        x.fieldname.clone()
                    } else {
                        x.aliasname.clone()
                    },
                    type_code: x.sqltype,
                    display_size,
                    internal_size: x.sqllen,
                    precision,
                    scale: x.sqlscale,
                    nullable: x.null_ok,
                    field_name: x.fieldname.clone(),
                    table_name: x.relname.clone(),
                    owner_name: x.ownname.clone(),
                }
            })
            .collect()
    }

    pub fn column_metadata(
        &self,
        col: usize,
    ) -> Option<(
        u32,  // sqltype
        i32,  // sqlscale
        i32,  // sqlsubtype
        i32,  // sqllen
        bool, // null_ok
        &str, // fieldname
        &str, // relname
        &str, // ownname
    )> {
        if col < self.xsqlda.len() {
            let x = &self.xsqlda[col];
            let meta_data = (
                x.sqltype,
                x.sqlscale,
                x.sqlsubtype,
                x.sqllen,
                x.null_ok,
                x.fieldname.as_str(),
                x.relname.as_str(),
                x.ownname.as_str(),
            );
            Some(meta_data)
        } else {
            None
        }
    }

    fn calc_blr(&self) -> Result<Vec<u8>, Error> {
        columns_blr(&self.xsqlda)
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        self.conn._free_statement(self.stmt_handle, DSQL_DROP);
        // Statement com autocommit descartado (inclusive sem ter sido executado): a transacao
        // padrao que o prepare abriu nao fica aberta.
        if should_autocommit(self.autocommit, self.explicit_trans) {
            self.conn.release_default_if_clean();
        }
    }
}

pub(crate) fn columns_blr(xsqlda: &[XSQLVar]) -> Result<Vec<u8>, Error> {
    let ln = xsqlda.len() * 2;
    let mut blr: Vec<u8> = vec![5, 2, 4, 0, (ln & 255) as u8, (ln >> 8) as u8];

    for x in xsqlda {
        // Tipo sem descritor BLR (TZ estendido) e erro claro, nunca panic nem BLR errado.
        let descriptor: Vec<u8> = match x.sqltype {
            SQL_TYPE_NULL => vec![14, 0, 0],
            SQL_TYPE_TIMESTAMP_TZ_EX | SQL_TYPE_TIME_TZ_EX => {
                return Err(Error::ValueError(ValueError::new(
                    "tipo com fuso estendido nao e suportado no fetch",
                )));
            }
            _ => Vec::new(),
        };
        if !descriptor.is_empty() {
            blr.extend(&descriptor);
            blr.extend(vec![7, 0]);
            continue;
        }
        let map = hashmap! {
            SQL_TYPE_VARYING => vec![37, (x.sqllen & 255) as u8, (x.sqllen >> 8) as u8],
            SQL_TYPE_TEXT => vec![14, (x.sqllen & 255) as u8, (x.sqllen >> 8) as u8],
            SQL_TYPE_LONG => vec![8, x.sqlscale as u8],
            SQL_TYPE_SHORT => vec![7, x.sqlscale as u8],
            SQL_TYPE_INT64 => vec![16, x.sqlscale as u8],
            SQL_TYPE_INT128 => vec![26, x.sqlscale as u8],
            SQL_TYPE_QUAD => vec![9, x.sqlscale as u8],
            SQL_TYPE_DEC_FIXED => vec![26, x.sqlscale as u8],
            SQL_TYPE_DOUBLE => vec![27],
            SQL_TYPE_FLOAT => vec![10],
            SQL_TYPE_D_FLOAT => vec![11],
            SQL_TYPE_DATE => vec![12],
            SQL_TYPE_TIME => vec![13],
            SQL_TYPE_TIMESTAMP => vec![35],
            SQL_TYPE_BLOB => vec![9, 0],
            SQL_TYPE_ARRAY => vec![9, 0],
            SQL_TYPE_BOOLEAN => vec![23],
            SQL_TYPE_DEC64 => vec![24],
            SQL_TYPE_DEC128 => vec![25],
            SQL_TYPE_TIME_TZ => vec![28],
            SQL_TYPE_TIMESTAMP_TZ => vec![29],
        };
        match map.get(&x.sqltype) {
            Some(d) => blr.extend(d),
            None => {
                return Err(Error::ValueError(ValueError::new(
                    "tipo de coluna sem descritor BLR",
                )));
            }
        }
        blr.extend(vec![7, 0]);
    }
    blr.extend(vec![255, 76]);

    Ok(blr)
}

#[cfg(test)]
mod tests_cursor {
    use super::*;

    #[test]
    fn select_for_update_opens_a_cursor_and_returning_is_a_singleton() {
        assert!(opens_cursor(ISC_INFO_SQL_STMT_SELECT));
        assert!(opens_cursor(ISC_INFO_SQL_STMT_SELECT_FOR_UPD));
        for t in [
            ISC_INFO_SQL_STMT_INSERT,
            ISC_INFO_SQL_STMT_UPDATE,
            ISC_INFO_SQL_STMT_DELETE,
            ISC_INFO_SQL_STMT_DDL,
            ISC_INFO_SQL_STMT_EXEC_PROCEDURE,
        ] {
            assert!(!opens_cursor(t), "{t}");
        }
        assert!(returns_singleton(ISC_INFO_SQL_STMT_EXEC_PROCEDURE, 2));
        assert!(!returns_singleton(ISC_INFO_SQL_STMT_EXEC_PROCEDURE, 0));
        assert!(!returns_singleton(ISC_INFO_SQL_STMT_UPDATE, 2));
    }

    #[test]
    fn only_a_plain_select_is_not_pending_work() {
        assert!(is_pure_select(ISC_INFO_SQL_STMT_SELECT));
        for t in [
            ISC_INFO_SQL_STMT_SELECT_FOR_UPD,
            ISC_INFO_SQL_STMT_EXEC_PROCEDURE,
            ISC_INFO_SQL_STMT_INSERT,
            ISC_INFO_SQL_STMT_UPDATE,
            ISC_INFO_SQL_STMT_DELETE,
            ISC_INFO_SQL_STMT_DDL,
            0,
        ] {
            assert!(!is_pure_select(t), "{t}");
        }
    }

    #[test]
    fn autocommit_never_applies_inside_an_explicit_transaction() {
        assert!(should_autocommit(true, None));
        assert!(!should_autocommit(true, Some(7)));
        assert!(!should_autocommit(false, None));
        assert!(!should_autocommit(false, Some(7)));
    }
}
