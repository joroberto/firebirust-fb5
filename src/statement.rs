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

use std::collections::VecDeque;

pub(crate) const DSQL_CLOSE: i32 = 1;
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

/// EXECUTE PROCEDURE com colunas de saida (inclui DML ... RETURNING): resposta de uma linha.
pub(crate) fn returns_singleton(stmt_type: u32, output_columns: usize) -> bool {
    stmt_type == ISC_INFO_SQL_STMT_EXEC_PROCEDURE && output_columns > 0
}

/// Autocommit so vale na transacao padrao da conexao; dentro de transacao explicita o
/// statement nunca confirma sozinho (quem decide e o `commit` da transacao).
pub(crate) fn should_autocommit(autocommit: bool, explicit: Option<i32>) -> bool {
    autocommit && explicit.is_none()
}

/// Cursor aberto no servidor: fecha (`DSQL_CLOSE`) ao sair de escopo, por qualquer caminho (fim,
/// erro no meio das linhas, BLOB que nao deu para ler, panic). Com ele aberto o servidor recusa
/// executar o statement de novo. Canal que ja falhou: nada e enviado.
struct OpenCursor<'conn> {
    conn: &'conn Connection,
    stmt_handle: i32,
}

impl OpenCursor<'_> {
    /// Fim normal com autocommit: fecha e confirma num envio so quando da.
    fn close_and_commit(self) -> Result<(), Error> {
        // Dai em diante o fechamento ja foi (ou o canal acabou): o `Drop` nao repete.
        let cursor = std::mem::ManuallyDrop::new(self);
        if cursor.conn.close_cursor_and_commit(cursor.stmt_handle)? {
            return Ok(());
        }
        cursor.conn._free_statement(cursor.stmt_handle, DSQL_CLOSE);
        cursor.conn.finish_autocommit()
    }
}

impl Drop for OpenCursor<'_> {
    fn drop(&mut self) {
        self.conn._free_statement(self.stmt_handle, DSQL_CLOSE);
    }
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
    /// Descritor (BLR) das colunas de saida, montado na primeira execucao que le linhas.
    blr: Vec<u8>,
    /// Linhas pedidas ao servidor de cada vez.
    rows_per_fetch: u32,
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
        rows_per_fetch: u32,
    ) -> Statement<'_> {
        Statement {
            conn,
            explicit_trans: trans,
            stmt_handle,
            stmt_type,
            xsqlda,
            autocommit,
            params: Vec::new(),
            blr: Vec::new(),
            rows_per_fetch,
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
        // Sem autocommit na transacao padrao, TODA execucao (SELECT incluido) e trabalho pendente
        // ate o commit explicito: no Firebird 5 um DML com RETURNING de varias linhas chega como
        // SELECT, entao o tipo nao distingue leitura de gravacao. A limpeza automatica so vale
        // para os caminhos com autocommit.
        if self.explicit_trans.is_none() && !self.autocommit {
            self.conn.mark_dirty();
        }

        if opens_cursor(self.stmt_type) {
            // Pipeline execute+fetch: sends both ops before reading responses
            self.describe_output()?;
            self.conn._execute_and_request_rows(
                trans,
                self.stmt_handle,
                self.params.as_slice(),
                &self.blr,
                self.rows_per_fetch,
            )?;
            let cursor = OpenCursor { conn: self.conn, stmt_handle: self.stmt_handle };
            let (first_batch, more_data) = self.conn._read_rows(&self.xsqlda)?;
            rows.extend(first_batch);

            // Fetch remaining rows if more data available
            if more_data {
                loop {
                    let (batch, more) = self.conn._fetch(self.stmt_handle, self.rows_per_fetch, &self.xsqlda)?;
                    rows.extend(batch);
                    if !more {
                        break;
                    }
                }
            }

            self.resolve_blobs(&mut rows, trans)?;
            self.last_affected = Some(rows.len());
            // Autocommit na transacao padrao: fim da leitura encerra a transacao.
            if should_autocommit(self.autocommit, self.explicit_trans) {
                cursor.close_and_commit()?;
            } else {
                drop(cursor);
            }
        } else if returns_singleton(self.stmt_type, self.xsqlda.len()) {
            // EXECUTE PROCEDURE com saida e DML ... RETURNING: uma linha so, por op_execute2.
            self.describe_output()?;
            let row = self.conn._execute_singleton(
                trans,
                self.stmt_handle,
                self.params.as_slice(),
                &self.blr,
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

    fn describe_output(&mut self) -> Result<(), Error> {
        if self.blr.is_empty() {
            self.blr = columns_blr(&self.xsqlda)?;
        }
        Ok(())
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
    let mut blr = Vec::with_capacity(8 + xsqlda.len() * 5);
    blr.extend([5, 2, 4, 0, (ln & 255) as u8, (ln >> 8) as u8]);
    for x in xsqlda {
        let (low, high) = ((x.sqllen & 255) as u8, (x.sqllen >> 8) as u8);
        let scale = x.sqlscale as u8;
        let descriptor: &[u8] = match x.sqltype {
            SQL_TYPE_VARYING => &[37, low, high],
            SQL_TYPE_TEXT => &[14, low, high],
            SQL_TYPE_LONG => &[8, scale],
            SQL_TYPE_SHORT => &[7, scale],
            SQL_TYPE_INT64 => &[16, scale],
            SQL_TYPE_INT128 | SQL_TYPE_DEC_FIXED => &[26, scale],
            SQL_TYPE_QUAD => &[9, scale],
            SQL_TYPE_DOUBLE => &[27],
            SQL_TYPE_FLOAT => &[10],
            SQL_TYPE_D_FLOAT => &[11],
            SQL_TYPE_DATE => &[12],
            SQL_TYPE_TIME => &[13],
            SQL_TYPE_TIMESTAMP => &[35],
            SQL_TYPE_BLOB | SQL_TYPE_ARRAY => &[9, 0],
            SQL_TYPE_BOOLEAN => &[23],
            SQL_TYPE_DEC64 => &[24],
            SQL_TYPE_DEC128 => &[25],
            SQL_TYPE_TIME_TZ => &[28],
            SQL_TYPE_TIMESTAMP_TZ => &[29],
            SQL_TYPE_NULL => &[14, 0, 0],
            // Tipo sem descritor e erro claro, nunca panic nem BLR errado.
            SQL_TYPE_TIMESTAMP_TZ_EX | SQL_TYPE_TIME_TZ_EX => {
                return Err(Error::ValueError(ValueError::new(
                    "tipo com fuso estendido nao e suportado no fetch",
                )));
            }
            _ => {
                return Err(Error::ValueError(ValueError::new(
                    "tipo de coluna sem descritor BLR",
                )));
            }
        };
        blr.extend_from_slice(descriptor);
        blr.extend([7, 0]);
    }
    blr.extend([255, 76]);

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

    /// Descritor de cada tipo que o driver le (o que o servidor recebe no fetch).
    #[test]
    fn columns_blr_of_every_type() {
        for (sqltype, descriptor) in [
            (SQL_TYPE_VARYING, &[37, 44, 1][..]), (SQL_TYPE_TEXT, &[14, 44, 1]),
            (SQL_TYPE_LONG, &[8, 254]), (SQL_TYPE_SHORT, &[7, 254]), (SQL_TYPE_INT64, &[16, 254]),
            (SQL_TYPE_INT128, &[26, 254]), (SQL_TYPE_DEC_FIXED, &[26, 254]), (SQL_TYPE_QUAD, &[9, 254]),
            (SQL_TYPE_DOUBLE, &[27]), (SQL_TYPE_FLOAT, &[10]), (SQL_TYPE_D_FLOAT, &[11]),
            (SQL_TYPE_DATE, &[12]), (SQL_TYPE_TIME, &[13]), (SQL_TYPE_TIMESTAMP, &[35]),
            (SQL_TYPE_BLOB, &[9, 0]), (SQL_TYPE_ARRAY, &[9, 0]), (SQL_TYPE_BOOLEAN, &[23]),
            (SQL_TYPE_DEC64, &[24]), (SQL_TYPE_DEC128, &[25]), (SQL_TYPE_TIME_TZ, &[28]),
            (SQL_TYPE_TIMESTAMP_TZ, &[29]), (SQL_TYPE_NULL, &[14, 0, 0]),
        ] {
            let mut x = XSQLVar::new();
            (x.sqltype, x.sqllen, x.sqlscale) = (sqltype, 300, -2);
            let mut expected = vec![5, 2, 4, 0, 2, 0];
            expected.extend(descriptor);
            expected.extend([7, 0, 255, 76]);
            assert_eq!(columns_blr(&[x]).unwrap(), expected, "{sqltype}");
        }
        for sqltype in [SQL_TYPE_TIMESTAMP_TZ_EX, SQL_TYPE_TIME_TZ_EX, 1] {
            let mut x = XSQLVar::new();
            x.sqltype = sqltype;
            assert!(columns_blr(&[x]).is_err());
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
