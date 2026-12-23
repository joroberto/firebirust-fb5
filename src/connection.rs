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

use std::cell::RefCell;
use std::collections::HashMap;

use super::cellvalue::CellValue;
use super::conn_params::ConnParams;
use super::error::Error;
use super::params::Params;
use super::statement::{DSQL_CLOSE, Statement};
use super::transaction::*;
use super::wireprotocol::*;
use super::xsqlvar::XSQLVar;
use super::*;

pub struct Connection {
    wp: RefCell<WireProtocol>,
    /// Transacao padrao dos metodos da conexao: so existe sob demanda (-1 = nenhuma). READ
    /// COMMITTED + REC_VERSION, encerrada (sem retaining) no commit/rollback e no fim de cada
    /// statement com autocommit, para uma conexao ociosa nao prender o OAT do servidor.
    trans_handle: std::cell::Cell<i32>,
    /// Ha trabalho nao confirmado na transacao padrao (statement SEM autocommit executou DML):
    /// limpezas automaticas nao a desfazem.
    dirty: std::cell::Cell<bool>,
    /// A transacao padrao e um snapshot mantido (`hold_snapshot`): o autocommit nao a encerra.
    held: std::cell::Cell<bool>,
    conn_params: ConnParams,
    conn_options: HashMap<String, String>,
}

impl Connection {
    pub fn connect(conn_string: &str) -> Result<Connection, Error> {
        let (mut conn_params, conn_options) = ConnParams::from_url(conn_string)?;
        let mut wp = WireProtocol::new(&conn_params, &conn_options)?;
        let (client_public, client_secret) = srp::get_client_seed();
        wp.op_connect(
            &conn_params.db_name,
            &conn_params.username,
            &conn_params.password,
            &conn_options,
            &client_public,
        )?;
        wp.parse_connect_response(
            &conn_params.username,
            &conn_params.password,
            &conn_options,
            &client_public,
            &client_secret,
        )?;

        wp.op_attach(
            &conn_params.db_name,
            &conn_params.username,
            &conn_params.password,
            &conn_options["role"],
        )?;
        let (db_handle, _, _) = wp.op_response()?;
        wp.db_handle = db_handle;
        // A senha so serve ate aqui; a Connection nao a usa de novo.
        utils::wipe_string(&mut conn_params.password);

        Ok(Connection {
            wp: RefCell::new(wp),
            trans_handle: std::cell::Cell::new(-1),
            dirty: std::cell::Cell::new(false),
            held: std::cell::Cell::new(false),
            conn_params,
            conn_options,
        })
    }

    pub fn create_database(conn_string: &str) -> Result<Connection, Error> {
        let (conn_params, conn_options) = ConnParams::from_url(conn_string)?;
        let mut wp = WireProtocol::new(&conn_params, &conn_options)?;
        let (client_public, client_secret) = srp::get_client_seed();
        wp.op_connect(
            &conn_params.db_name,
            &conn_params.username,
            &conn_params.password,
            &conn_options,
            &client_public,
        )?;
        wp.parse_connect_response(
            &conn_params.username,
            &conn_params.password,
            &conn_options,
            &client_public,
            &client_secret,
        )?;

        // Ja validado em ConnParams::from_url; sem unwrap mesmo assim.
        let page_size: u32 = conn_options["page_size"].parse().map_err(|_| {
            crate::error::UrlError::InvalidValue("page_size".to_string(), conn_options["page_size"].clone())
        })?;

        wp.op_create(
            &conn_params.db_name,
            &conn_params.username,
            &conn_params.password,
            &conn_options["role"],
            page_size,
        )?;
        let (db_handle, _, _) = wp.op_response()?;
        wp.db_handle = db_handle;

        Ok(Connection {
            wp: RefCell::new(wp),
            trans_handle: std::cell::Cell::new(-1),
            dirty: std::cell::Cell::new(false),
            held: std::cell::Cell::new(false),
            conn_params,
            conn_options,
        })
    }

    /// Transacao padrao, aberta agora se ainda nao ha (READ COMMITTED + REC_VERSION).
    pub(crate) fn default_trans(&self) -> Result<i32, Error> {
        let current = self.trans_handle.get();
        if current >= 0 {
            return Ok(current);
        }
        let mut wp = self.wp.borrow_mut();
        wp.op_transaction_with_options(&super::transaction::TransactionOptions::default())?;
        let (handle, _, _) = wp.op_response()?;
        self.trans_handle.set(handle);
        Ok(handle)
    }

    /// Fixa um SNAPSHOT somente leitura como transacao padrao: todos os statements da conexao
    /// (cursores, metadados) enxergam o mesmo instante do banco ate `commit()`/`rollback()`. O
    /// autocommit NAO a encerra. Para copiar varias tabelas de uma origem viva sem que um pai
    /// inserido depois da copia dos pais apareca nos filhos.
    pub fn hold_snapshot(&mut self) -> Result<(), Error> {
        if self.trans_handle.get() >= 0 {
            self.end_default(true)?;
        }
        let mut wp = self.wp.borrow_mut();
        wp.op_transaction_with_options(&super::transaction::TransactionOptions::snapshot_read_only())?;
        let (handle, _, _) = wp.op_response()?;
        self.trans_handle.set(handle);
        self.held.set(true);
        self.dirty.set(false);
        Ok(())
    }

    /// Fim de um statement com autocommit na transacao padrao: confirma e encerra, exceto se for
    /// o snapshot mantido.
    pub(crate) fn finish_autocommit(&self) -> Result<(), Error> {
        if self.held.get() {
            return Ok(());
        }
        self.end_default(true)
    }

    pub(crate) fn mark_dirty(&self) {
        self.dirty.set(true);
    }

    /// Caminho de erro/descarte de um statement com autocommit: se a transacao padrao esta aberta
    /// e SEM trabalho pendente (nem snapshot mantido), desfaz-a para a conexao nao ficar ociosa com
    /// ela aberta. Melhor esforco.
    pub(crate) fn release_default_if_clean(&self) {
        if self.trans_handle.get() < 0 || self.dirty.get() || self.held.get() {
            return;
        }
        if self.wp.borrow().channel_failed() {
            return;
        }
        let _ = self.end_default(false);
    }

    /// Ao devolver ao pool: o que sobrou na transacao padrao e abandonado (rollback).
    pub(crate) fn reset_default_for_pool(&self) {
        if self.trans_handle.get() < 0 || self.wp.borrow().channel_failed() {
            return;
        }
        self.held.set(false);
        self.dirty.set(false);
        // Rollback recusado: a transacao antiga segue aberta aqui. A conexao e descartada; soltar
        // o canal faz o servidor desfazer.
        self.wp.borrow_mut().begin_cleanup();
        let ended = self.end_default(false);
        let mut wp = self.wp.borrow_mut();
        match ended {
            Ok(()) => wp.end_cleanup(),
            Err(_) => wp.mark_channel_failed(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        wire: WireProtocol,
        conn_params: ConnParams,
        conn_options: HashMap<String, String>,
    ) -> Connection {
        Connection {
            wp: RefCell::new(wire),
            trans_handle: std::cell::Cell::new(-1),
            dirty: std::cell::Cell::new(false),
            held: std::cell::Cell::new(false),
            conn_params,
            conn_options,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_next_response_handle(&self) -> i32 {
        self.wp.borrow_mut().op_response().unwrap().0
    }

    #[cfg(test)]
    pub(crate) fn test_default_handle(&self) -> i32 {
        self.trans_handle.get()
    }

    #[cfg(test)]
    pub(crate) fn test_set_default(&self, handle: i32) {
        self.trans_handle.set(handle);
    }

    /// Encerra a transacao padrao (commit ou rollback final, sem retaining). Sem transacao: nada.
    fn end_default(&self, commit: bool) -> Result<(), Error> {
        let handle = self.trans_handle.get();
        if handle < 0 {
            return Ok(());
        }
        let mut wp = self.wp.borrow_mut();
        if commit {
            wp.op_commit(handle)?;
        } else {
            wp.op_rollback(handle)?;
        }
        wp.op_response_end()?;
        self.trans_handle.set(-1);
        self.held.set(false);
        self.dirty.set(false);
        Ok(())
    }

    /// `trans`: `Some(handle)` = transacao explicita (nunca confirmada aqui); `None` = a padrao
    /// da conexao, confirmada e encerrada ao fim (autocommit).
    pub(crate) fn _execute_batch(&mut self, query: &str, trans: Option<i32>) -> Result<(), Error> {
        let handle = match trans {
            Some(h) => h,
            None => self.default_trans()?,
        };
        let executed = {
            let mut wp = self.wp.borrow_mut();
            wp.op_exec_immediate(handle, query)
                .and_then(|_| wp.op_response().map(|_| ()))
        };
        if let Err(e) = executed {
            if trans.is_none() {
                self.release_default_if_clean();
            }
            return Err(e);
        }
        if trans.is_none() {
            self.finish_autocommit()?;
        }
        Ok(())
    }

    pub fn execute_batch(&mut self, query: &str) -> Result<(), Error> {
        self._execute_batch(query, None)
    }

    pub(crate) fn _execute<P: Params>(
        &mut self,
        query: &str,
        params: P,
        trans: Option<i32>,
    ) -> Result<(), Error> {
        let trans_handle = match trans {
            Some(h) => h,
            None => self.default_trans()?,
        };
        let (stmt_handle, stmt_type, xsqlda) = match self.prepare_wire(query, trans_handle) {
            Ok(parts) => parts,
            Err(e) => {
                if trans.is_none() {
                    self.release_default_if_clean();
                }
                return Err(e);
            }
        };
        let rows = self.rows_per_fetch(query);
        // Dentro de transacao explicita nunca confirma sozinho; na padrao, autocommit.
        let mut stmt = Statement::new(self, trans, stmt_handle, stmt_type, xsqlda, trans.is_none(), rows);
        stmt.execute(params)?;

        Ok(())
    }

    /// Linhas por pedido. O servidor le por conta propria mais um lote do mesmo tamanho depois de
    /// responder; com trava no SQL (`WITH LOCK`) um pedido maior travaria mais registros adiante,
    /// entao nesse caso nunca passa do padrao.
    fn rows_per_fetch(&self, query: &str) -> u32 {
        let size = self.wp.borrow().fetch_size;
        if size > DEFAULT_FETCH_SIZE && query.to_ascii_uppercase().contains("LOCK") {
            DEFAULT_FETCH_SIZE
        } else {
            size
        }
    }

    /// Aloca e prepara o statement e le o describe (3o item da resposta; o 2o e o oid).
    fn prepare_wire(
        &self,
        query: &str,
        trans_handle: i32,
    ) -> Result<(i32, u32, Vec<XSQLVar>), Error> {
        let mut wp = self.wp.borrow_mut();
        let mut stmt_handle = if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND {
            wp.pack_allocate_statement(); // sai junto com o prepare
            wp.lazy_response_count += 1;
            -1
        } else {
            wp.op_allocate_statement()?;
            let (stmt_handle, _, _) = wp.op_response()?;
            stmt_handle
        };

        wp.op_prepare_statement(stmt_handle, trans_handle, query)?;
        if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND && wp.lazy_response_count > 0 {
            wp.lazy_response_count -= 1;
            match wp.op_response() {
                Ok((h, _, _)) => stmt_handle = h,
                Err(e) => {
                    // O allocate falhou com erro SQL: a resposta do prepare, ja pedido (com handle
                    // -1), ainda vem atras. Consome-a (prazo curto) para nao ficar orfa e
                    // desalinhar o proximo comando; se nao vier, o canal e inutilizado.
                    if !wp.channel_failed() && matches!(e, Error::FirebirdError(_)) {
                        wp.begin_cleanup();
                        let _ = wp.op_response();
                        wp.end_cleanup();
                    }
                    return Err(e);
                }
            }
        }
        let (_, _, buf) = wp.op_response()?;
        let (stmt_type, xsqlda) = wp.parse_xsqlda(&buf, stmt_handle)?;
        Ok((stmt_handle, stmt_type, xsqlda))
    }

    pub fn execute<P: Params>(&mut self, query: &str, params: P) -> Result<(), Error> {
        self._execute(query, params, None)
    }

    /// Commit and finalize the transaction (for Transaction struct)
    pub(crate) fn _commit_final(&self, trans_handle: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_commit(trans_handle)?;
        wp.op_response_end()?;
        Ok(())
    }

    /// Confirma e encerra a transacao padrao (se ha uma aberta; tambem encerra o snapshot mantido).
    pub fn commit(&self) -> Result<(), Error> {
        self.end_default(true)
    }

    pub(crate) fn _begin_trans(&mut self) -> Result<i32, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_transaction(false)?;
        let (trans_handle, _, _) = wp.op_response()?;
        Ok(trans_handle)
    }

    pub(crate) fn _begin_trans_with_options(&mut self, options: &super::transaction::TransactionOptions) -> Result<i32, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_transaction_with_options(options)?;
        let (trans_handle, _, _) = wp.op_response()?;
        Ok(trans_handle)
    }

    /// Rollback and finalize the transaction (for Transaction struct)
    pub(crate) fn _rollback_final(&mut self, trans_handle: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_rollback(trans_handle)?;
        wp.op_response_end()?;
        Ok(())
    }

    /// Desfaz e encerra a transacao padrao (se ha uma aberta).
    pub fn rollback(&mut self) -> Result<(), Error> {
        self.end_default(false)
    }

    pub fn _prepare(&mut self, query: &str, trans: Option<i32>, autocommit: bool) -> Result<Statement<'_>, Error> {
        let trans_handle = match trans {
            Some(h) => h,
            None => self.default_trans()?,
        };
        let (stmt_handle, stmt_type, xsqlda) = match self.prepare_wire(query, trans_handle) {
            Ok(parts) => parts,
            Err(e) => {
                // Prepare que falha nao deixa a transacao padrao aberta.
                if trans.is_none() {
                    self.release_default_if_clean();
                }
                return Err(e);
            }
        };
        Ok(Statement::new(
            self,
            trans,
            stmt_handle,
            stmt_type,
            xsqlda,
            autocommit,
            self.rows_per_fetch(query),
        ))
    }

    pub fn prepare(&mut self, query: &str) -> Result<Statement<'_>, Error> {
        self._prepare(query, None, true)
    }

    /// Prepare a statement without autocommit (for use in transactions)
    pub fn prepare_no_autocommit(&mut self, query: &str) -> Result<Statement<'_>, Error> {
        self._prepare(query, None, false)
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        Transaction::new(self)
    }

    /// Start a transaction with custom options (isolation level, lock wait, etc.)
    pub fn transaction_with_options(&mut self, options: super::transaction::TransactionOptions) -> Result<Transaction<'_>, Error> {
        Transaction::with_options(self, options)
    }

    // methods for Statement

    pub(crate) fn _execute_statement(
        &self,
        trans_handle: i32,
        stmt_handle: i32,
        stmt_type: u32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
    ) -> Result<Option<usize>, Error> {
        let mut wp = self.wp.borrow_mut();
        // Contagem real de INSERT/UPDATE/DELETE no mesmo envio do execute (sem ida e volta a mais).
        wp.execute_dml(stmt_handle, trans_handle, params, stmt_type)
    }

    pub(crate) fn _execute_singleton(
        &self,
        trans_handle: i32,
        stmt_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        blr: &[u8],
        xsqlda: &[XSQLVar],
    ) -> Result<Vec<CellValue>, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.execute_singleton(stmt_handle, trans_handle, params, blr, xsqlda)
    }

    /// Pipeline execute+fetch: sends both ops before reading any response.
    /// Saves 1 network round-trip per SELECT query. `Ok` = cursor aberto; as linhas pedidas sao
    /// lidas por `_read_rows`.
    pub(crate) fn _execute_and_request_rows(
        &self,
        trans_handle: i32,
        stmt_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        blr: &[u8],
        rows: u32,
    ) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.execute_and_request_rows(stmt_handle, trans_handle, params, blr, rows)
    }

    pub(crate) fn _read_rows(
        &self,
        xsqlda: &[XSQLVar],
    ) -> Result<(Vec<Vec<CellValue>>, bool), Error> {
        self.wp.borrow_mut().op_fetch_response(xsqlda)
    }

    #[cfg(test)]
    pub(crate) fn test_break(&self) {
        self.wp.borrow_mut().mark_channel_failed();
    }

    /// A conexao esta inutilizada (falha de I/O ou de protocolo)? Quem a guarda (pool) a descarta.
    pub fn is_broken(&self) -> bool {
        self.wp.borrow().channel_failed()
    }

    pub(crate) fn _fetch(
        &self,
        stmt_handle: i32,
        rows: u32,
        xsqlda: &[XSQLVar],
    ) -> Result<(Vec<Vec<CellValue>>, bool), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_fetch(stmt_handle, &[], rows)?;
        wp.op_fetch_response(xsqlda)
    }

    pub(crate) fn _get_blob_segments(
        &self,
        blob_id: &Vec<u8>,
        trans_handle: i32,
    ) -> Result<Vec<u8>, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.get_blob_segments(blob_id, trans_handle)
    }

    /// Fecha o cursor no MESMO envio do commit que encerra a transacao padrao, quando esse commit
    /// e certo (respostas adiadas, transacao aberta, sem trabalho pendente nem snapshot mantido).
    /// `false` = nada foi feito; quem chama fecha o cursor na hora e segue o caminho normal.
    pub(crate) fn close_cursor_and_commit(&self, stmt_handle: i32) -> Result<bool, Error> {
        {
            let mut wp = self.wp.borrow_mut();
            let lazy = (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND;
            if !lazy || wp.channel_failed() || self.trans_handle.get() < 0 || self.dirty.get() || self.held.get() {
                return Ok(false);
            }
            wp.pack_free_statement(stmt_handle, DSQL_CLOSE);
            wp.lazy_response_count += 1;
        }
        self.end_default(true)?;
        Ok(true)
    }

    pub(crate) fn _free_statement(&self, stmt_handle: i32, drop_type: i32) -> () {
        let mut wp = self.wp.borrow_mut();
        // Canal que ja falhou: nada a enviar nem a esperar.
        if wp.channel_failed() {
            return;
        }
        // Silently ignore errors during cleanup - Drop implementations should never panic
        if let Ok(()) = wp.op_free_statement(stmt_handle, drop_type) {
            if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND {
                wp.lazy_response_count += 1;
            } else {
                wp.begin_cleanup();
                let _ = wp.op_response();
                wp.end_cleanup();
            }
        }
    }

    // methods for Transaction
    pub(crate) fn drop_transaction(&self, trans_handle: i32) -> () {
        let mut wp = self.wp.borrow_mut();
        // Canal que ja falhou: nada a enviar nem a esperar (antes: mais um prazo inteiro).
        if wp.channel_failed() {
            return;
        }
        wp.begin_cleanup();
        // Silently ignore errors during cleanup - Drop implementations should never panic
        if let Ok(()) = wp.op_rollback(trans_handle) {
            let _ = wp.op_response_end();
        }
        wp.end_cleanup();
    }

    // ===== Event Methods (POST_EVENT support) =====

    /// Queue events for notification
    /// Returns an event_id that can be used with wait_for_event and cancel_events
    pub fn queue_events(&self, event_buffer: &[u8]) -> Result<i32, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_que_events(event_buffer)
    }

    /// Wait for an event notification with timeout
    /// Returns Some(result_buffer) if event fired, None if timeout
    pub fn wait_for_event(&self, _event_id: i32, timeout_ms: u32) -> Result<Option<Vec<u8>>, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.wait_for_event(timeout_ms)
    }

    /// Cancel previously queued events
    pub fn cancel_events(&self, event_id: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_cancel_events(event_id)
    }

    /// Extract complete database schema DDL
    /// Similar to `isql -x` command
    pub fn extract_ddl(&mut self) -> Result<String, Error> {
        crate::ddl_extractor::extract_ddl(self)
    }
}

#[cfg(test)]
pub(crate) mod tests_tx {
    use super::*;
    use crate::wireprotocol::fluxo_de_fio::{gds_error, response, response_buf, wire};
    use std::time::{Duration, Instant};

    pub(crate) fn connection(bytes: Vec<u8>) -> Connection {
        let (params, options) = ConnParams::from_url("firebird://u:p@127.0.0.1:1/db").unwrap();
        Connection::for_test(wire(bytes, 3), params, options)
    }

    fn records(insert: u32) -> Vec<u8> {
        let mut body = vec![14u8, 4, 0];
        body.extend(insert.to_le_bytes());
        body.push(ISC_INFO_END);
        let mut buf = vec![ISC_INFO_SQL_RECORDS];
        buf.extend((body.len() as u16).to_le_bytes());
        buf.extend(body);
        buf.push(ISC_INFO_END);
        buf
    }

    #[test]
    fn no_transaction_exists_until_something_needs_it_and_commit_without_one_is_a_noop() {
        let conn = connection(Vec::new());
        assert_eq!(conn.trans_handle.get(), -1);
        let started = Instant::now();
        conn.commit().unwrap(); // nada a confirmar: nenhuma ida ao servidor (servidor mudo)
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(conn.trans_handle.get(), -1);
    }

    #[test]
    fn default_transaction_is_opened_on_demand_and_ended_without_retaining() {
        // begin -> handle 11; exec_immediate ok; commit (final) ok; sentinela
        let mut bytes = response(11, &[]);
        bytes.extend(response(0, &[]));
        bytes.extend(response(0, &[]));
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        conn.execute_batch("CREATE TABLE T (A INTEGER)").unwrap();
        assert_eq!(conn.trans_handle.get(), -1, "autocommit encerra a transacao padrao");
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9, "fio desalinhado");
    }

    #[test]
    fn explicit_transaction_batch_never_commits_by_itself() {
        // so a resposta do exec_immediate; nenhum commit/commit_retaining sai
        let mut bytes = response(0, &[]);
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        conn._execute_batch("CREATE TABLE T (A INTEGER)", Some(77)).unwrap();
        assert_eq!(conn.trans_handle.get(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9);
    }

    #[test]
    fn execute_reads_the_describe_from_the_buffer_and_counts_rows() {
        // begin(11); allocate -> stmt 5; prepare -> buffer com tipo INSERT (o oid e outra coisa);
        // execute + contagem (insert=1); commit; sentinela.
        let mut describe = vec![ISC_INFO_SQL_STMT_TYPE, 4, 0];
        describe.extend(ISC_INFO_SQL_STMT_INSERT.to_le_bytes());
        describe.push(ISC_INFO_END);
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response_buf(0, &describe, &[]));
        bytes.extend(response(0, &[]));
        bytes.extend(response_buf(0, &records(1), &[]));
        bytes.extend(response(0, &[])); // commit
        bytes.extend(response(0, &[])); // free_statement do Drop (sem lazy send)
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        conn.execute("INSERT INTO T VALUES (1)", ()).unwrap();
        assert_eq!(conn.trans_handle.get(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9, "describe lido do oid?");
    }

    #[test]
    fn prepared_statement_reports_the_real_rowcount_and_a_failed_commit_keeps_the_transaction() {
        let mut describe = vec![ISC_INFO_SQL_STMT_TYPE, 4, 0];
        describe.extend(ISC_INFO_SQL_STMT_UPDATE.to_le_bytes());
        describe.push(ISC_INFO_END);
        // begin(11), allocate(5), prepare, execute, contagem=0 -> UPDATE que nao casou; commit ok
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response_buf(0, &describe, &[]));
        bytes.extend(response(0, &[]));
        let mut upd = vec![ISC_INFO_SQL_RECORDS, 9, 0, 15, 4, 0, 1, 0, 0, 0, ISC_INFO_END, ISC_INFO_END];
        bytes.extend(response_buf(0, &upd, &[]));
        bytes.extend(response(0, &gds_error())); // commit com erro
        upd.clear();
        let mut conn = connection(bytes);
        {
            let mut stmt = conn.prepare("UPDATE T SET A=1").unwrap();
            // O commit do autocommit falha: o erro aparece e a contagem do UPDATE ja foi lida.
            assert!(stmt.query(()).is_err());
            assert_eq!(stmt.rowcount(), 1);
        }
        assert!(conn.trans_handle.get() >= 0, "commit que falhou nao esquece a transacao");
    }

    // ---- cursor sempre fechado (servidor com roteiro) ----

    use crate::fake_server::{FakeServer, Step, join};
    use crate::wireprotocol::fluxo_de_fio::{allocate_request, prepare_request, u32b, xdr};
    use crate::statement::columns_blr;

    const STMT: u32 = 5;
    const TRANS: i32 = 77;
    const SELECT: &str = "SELECT C FROM T";

    fn info_item(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend((value.len() as u16).to_le_bytes());
        v.extend(value);
        v
    }

    /// Describe de um statement com uma coluna de saida `(tipo, tamanho)`.
    fn describe_one_column(stmt_type: u32, sqltype: u32, sqllen: u32) -> Vec<u8> {
        let mut v = info_item(ISC_INFO_SQL_STMT_TYPE, &stmt_type.to_le_bytes());
        v.push(ISC_INFO_SQL_SELECT);
        v.extend(info_item(ISC_INFO_SQL_DESCRIBE_VARS, &1u32.to_le_bytes()));
        v.extend(info_item(ISC_INFO_SQL_SQLDA_SEQ, &1u32.to_le_bytes()));
        v.extend(info_item(ISC_INFO_SQL_TYPE, &(sqltype + 1).to_le_bytes()));
        v.extend(info_item(ISC_INFO_SQL_LENGTH, &sqllen.to_le_bytes()));
        v.extend(info_item(ISC_INFO_SQL_ALIAS, b"C"));
        v.push(ISC_INFO_SQL_DESCRIBE_END);
        v.push(ISC_INFO_END);
        v
    }

    fn one_column_blr(sqltype: u32, sqllen: i32) -> Vec<u8> {
        let mut x = XSQLVar::new();
        x.sqltype = sqltype;
        x.sqllen = sqllen;
        columns_blr(&[x]).unwrap()
    }

    fn execute_request(trans: i32) -> Vec<u8> {
        [OP_EXECUTE, STMT, trans as u32, 0, 0, 0, 0].iter().flat_map(|n| u32b(*n)).collect()
    }
    fn fetch_request(blr: &[u8]) -> Vec<u8> {
        fetch_rows_request(blr, 400)
    }
    fn fetch_rows_request(blr: &[u8], rows: u32) -> Vec<u8> {
        join(&[u32b(OP_FETCH), u32b(STMT), xdr(blr), u32b(0), u32b(rows)])
    }
    fn begin_request() -> Vec<u8> {
        let tpb = WireProtocol::tpb(&crate::transaction::TransactionOptions::default());
        join(&[u32b(OP_TRANSACTION), u32b(0), xdr(&tpb)])
    }
    fn end_request(op: u32) -> Vec<u8> {
        join(&[u32b(op), u32b(TRANS as u32)])
    }
    /// Transacao padrao aberta pelo prepare de um SELECT de uma coluna inteira.
    fn autocommit_select_steps(sql: &str) -> Vec<Step> {
        let describe = describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_LONG, 4);
        vec![
            Step::Expect(begin_request()),
            Step::Send(response(TRANS as u32, &[])),
            Step::Expect(join(&[allocate_request(), prepare_request(-1, TRANS, sql)])),
            Step::Send(join(&[response(STMT, &[]), response_buf(0, &describe, &[])])),
        ]
    }
    fn integers(stmt: &mut Statement<'_>) -> Result<Vec<i32>, Error> {
        stmt.query_map((), |r| r.get(0))?.collect()
    }
    fn sends(conn: &Connection) -> usize {
        conn.wp.borrow().sends()
    }

    /// Consulta curta com autocommit: allocate + prepare, execute + 1o pedido de linhas e fechar
    /// o cursor + commit saem cada par num envio so, e a consulta espera o servidor 4 vezes.
    #[test]
    fn a_short_autocommit_query_uses_one_send_per_round_trip() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        let mut steps = autocommit_select_steps(SELECT);
        steps.extend([
            Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
            Step::Send(join(&[response(0, &[]), integer_row(7), row_header(100, 0)])),
            Step::Expect(join(&[free_request(1), end_request(OP_COMMIT)])),
            // O erro do fechamento e de limpeza: descartado, como sempre.
            Step::Send(join(&[response(0, &gds_error()), response(0, &[])])),
            Step::Expect(free_request(2)),
        ]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn.prepare(SELECT).unwrap();
            assert_eq!(integers(&mut stmt).unwrap(), [7]);
        }
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(sends(&conn), 5, "begin, prepare, execute, commit e soltar o statement");
        drop(conn);
        server.verify();
    }

    /// Commit recusado depois de o fechamento ter ido junto: volta o erro do commit e a transacao
    /// e desfeita.
    #[test]
    fn a_refused_commit_after_the_joint_close_is_returned_and_rolled_back() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        let mut steps = autocommit_select_steps(SELECT);
        steps.extend([
            Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
            Step::Send(join(&[response(0, &[]), row_header(100, 0)])),
            Step::Expect(join(&[free_request(1), end_request(OP_COMMIT)])),
            Step::Send(join(&[response(0, &[]), response(0, &gds_error())])),
            Step::Expect(end_request(OP_ROLLBACK)),
            Step::Send(response(0, &[])),
            Step::Expect(free_request(2)),
        ]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn.prepare(SELECT).unwrap();
            assert!(matches!(stmt.query(()), Err(Error::FirebirdError(_))));
        }
        assert_eq!(conn.test_default_handle(), -1);
        drop(conn);
        server.verify();
    }

    /// Trabalho pendente de outro statement, snapshot mantido e transacao explicita: o cursor e
    /// fechado na hora, num envio proprio.
    #[test]
    fn the_cursor_close_waits_for_the_commit_only_when_the_commit_is_certain() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        for case in ["pendente", "snapshot", "explicita"] {
            let describe = describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_LONG, 4);
            let mut steps = Vec::from(prepare_steps(&describe));
            steps.extend([
                Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
                Step::Send(join(&[response(0, &[]), integer_row(7), row_header(100, 0)])),
                Step::Expect(free_request(1)),
            ]);
            if case == "pendente" {
                steps.push(Step::Expect(end_request(OP_COMMIT)));
                steps.push(Step::Send(join(&[response(0, &[]), response(0, &[])])));
            }
            steps.push(Step::Expect(free_request(2)));
            let server = FakeServer::new(steps);
            let mut conn = server.connection();
            if case != "explicita" {
                conn.test_set_default(TRANS);
                conn.dirty.set(case == "pendente");
                conn.held.set(case == "snapshot");
            }
            {
                let (trans, autocommit) = if case == "explicita" { (Some(TRANS), false) } else { (None, true) };
                let mut stmt = conn._prepare(SELECT, trans, autocommit).unwrap();
                assert_eq!(integers(&mut stmt).unwrap(), [7]);
            }
            // prepare, execute, fechar, [commit,] soltar
            assert_eq!(sends(&conn), if case == "pendente" { 5 } else { 4 }, "{case}");
            conn.test_set_default(-1);
            drop(conn);
            server.verify();
        }
    }

    /// Tamanho do pedido de linhas pela URL; o descritor das colunas so vai no 1o pedido de cada
    /// execucao; SQL com trava nunca passa de 400.
    #[test]
    fn the_fetch_size_option_and_the_descriptor_only_on_the_first_request() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        for (sql, rows) in [(SELECT, 1000), ("SELECT C FROM T WITH lock", 400)] {
            let mut steps = autocommit_select_steps(sql);
            for _ in 0..2 {
                steps.extend([
                    Step::Expect(join(&[execute_request(TRANS), fetch_rows_request(&blr, rows)])),
                    Step::Send(join(&[response(0, &[]), integer_row(1), row_header(0, 0)])),
                    Step::Expect(fetch_rows_request(&[], rows)),
                    Step::Send(join(&[integer_row(2), row_header(0, 0)])),
                    Step::Expect(fetch_rows_request(&[], rows)),
                    Step::Send(row_header(100, 0)),
                    Step::Expect(join(&[free_request(1), end_request(OP_COMMIT)])),
                    Step::Send(join(&[response(0, &[]), response(0, &[])])),
                    Step::Expect(begin_request()),
                    Step::Send(response(TRANS as u32, &[])),
                ]);
            }
            steps.truncate(steps.len() - 2);
            steps.push(Step::Expect(free_request(2)));
            let server = FakeServer::new(steps);
            let mut conn = server.connection_with("&fetch_size=1000");
            {
                let mut stmt = conn.prepare(sql).unwrap();
                for _ in 0..2 {
                    assert_eq!(integers(&mut stmt).unwrap(), [1, 2]);
                }
            }
            drop(conn);
            server.verify();
        }
    }
    fn free_request(mode: u32) -> Vec<u8> {
        join(&[u32b(OP_FREE_STATEMENT), u32b(STMT), u32b(mode)])
    }
    fn row_header(status: u32, count: u32) -> Vec<u8> {
        join(&[u32b(OP_FETCH_RESPONSE), u32b(status), u32b(count)])
    }
    fn integer_row(n: i32) -> Vec<u8> {
        join(&[row_header(0, 1), vec![0; 4], n.to_be_bytes().to_vec()])
    }
    fn prepare_steps(describe: &[u8]) -> [Step; 2] {
        [
            Step::Expect(join(&[allocate_request(), prepare_request(-1, TRANS, SELECT)])),
            Step::Send(join(&[response(STMT, &[]), response_buf(0, describe, &[])])),
        ]
    }

    #[test]
    fn a_failed_later_fetch_closes_the_cursor_so_the_statement_can_run_again() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        let mut steps = Vec::from(prepare_steps(&describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_LONG, 4)));
        steps.extend([
            Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
            Step::Send(join(&[response(0, &[]), integer_row(1), row_header(0, 0)])),
            Step::Expect(fetch_request(&[])),
            Step::Send(response(0, &gds_error())),
            Step::Expect(free_request(1)), // o cursor nao fica aberto no servidor
            Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
            Step::Send(join(&[
                response(0, &[]), // do fechamento
                response(0, &[]),
                integer_row(2),
                row_header(100, 0),
            ])),
            Step::Expect(free_request(1)),
            Step::Expect(free_request(2)),
        ]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn._prepare(SELECT, Some(TRANS), false).unwrap();
            match stmt.query(()) {
                Err(Error::FirebirdError(e)) => assert!(e.message.contains("arithmetic"), "{}", e.message),
                other => panic!("esperava o erro do fetch, veio {:?}", other.map(|_| ()).err()),
            }
            let rows: Vec<i32> = stmt.query_map((), |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
            assert_eq!(rows, [2]);
        }
        drop(conn);
        server.verify();
    }

    #[test]
    fn a_blob_that_cannot_be_read_closes_the_cursor_and_returns_the_blob_error() {
        let blr = one_column_blr(SQL_TYPE_BLOB, 8);
        let mut steps = Vec::from(prepare_steps(&describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_BLOB, 8)));
        steps.extend([
            Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
            Step::Send(join(&[
                response(0, &[]),
                row_header(0, 1),
                vec![0; 4],
                vec![9; 8], // id do BLOB
                row_header(100, 0),
            ])),
            Step::Expect(join(&[u32b(OP_OPEN_BLOB2), u32b(0), u32b(TRANS as u32), vec![9; 8]])),
            Step::Send(response(0, &gds_error())),
            Step::Expect(free_request(1)),
            Step::Expect(free_request(2)),
        ]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn._prepare(SELECT, Some(TRANS), false).unwrap();
            assert!(matches!(stmt.query(()), Err(Error::FirebirdError(ref e)) if e.message.contains("arithmetic")));
        }
        drop(conn);
        server.verify();
    }

    /// Coluna que o driver nao sabe pedir: o prepare funciona (da para ver as colunas) e o erro
    /// aparece na execucao, toda vez, sem mandar nada ao servidor.
    #[test]
    fn an_unsupported_column_fails_at_execution_not_at_prepare() {
        let describe = describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_TIMESTAMP_TZ_EX, 12);
        let mut steps = Vec::from(prepare_steps(&describe));
        steps.push(Step::Expect(free_request(2)));
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn._prepare(SELECT, Some(TRANS), false).unwrap();
            assert_eq!(stmt.column_names(), ["C"]);
            for _ in 0..2 {
                assert!(matches!(stmt.query(()), Err(Error::ValueError(_))));
            }
        }
        drop(conn);
        server.verify();
    }

    /// Execute recusado: nao ha cursor, entao nao ha o que fechar.
    #[test]
    fn a_refused_execute_does_not_send_a_cursor_close() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        let mut steps = Vec::from(prepare_steps(&describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_LONG, 4)));
        steps.extend([
            Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
            Step::Send(join(&[response(0, &gds_error()), response(0, &gds_error())])),
            Step::Expect(free_request(2)),
        ]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn._prepare(SELECT, Some(TRANS), false).unwrap();
            assert!(stmt.query(()).is_err());
        }
        drop(conn);
        server.verify();
    }

    fn describe_of(stmt_type: u32) -> Vec<u8> {
        let mut describe = vec![ISC_INFO_SQL_STMT_TYPE, 4, 0];
        describe.extend(stmt_type.to_le_bytes());
        describe.push(ISC_INFO_END);
        describe
    }

    #[test]
    fn prepare_dropped_without_executing_does_not_leave_the_default_transaction_open() {
        // begin(11), alloc(5), describe; ao soltar: free_statement e rollback; sentinela
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response_buf(0, &describe_of(ISC_INFO_SQL_STMT_INSERT), &[]));
        bytes.extend(response(0, &[])); // free_statement
        bytes.extend(response(0, &[])); // rollback da transacao padrao
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        let statement = conn.prepare("INSERT INTO T VALUES (1)").unwrap();
        drop(statement);
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9);
    }

    #[test]
    fn failed_prepare_or_execute_does_not_leave_the_default_transaction_open() {
        // execute(): o prepare falha (erro SQL); rollback; sentinela
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &[])); // rollback
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        assert!(conn.execute("BAD SQL", ()).is_err());
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9);
        // prepare() que falha
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &[]));
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        assert!(conn.prepare("BAD SQL").is_err());
        assert_eq!(conn.test_default_handle(), -1);
        // execute_batch com erro
        let mut bytes = response(11, &[]);
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &[]));
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        assert!(conn.execute_batch("BAD SQL").is_err());
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9);
    }

    #[test]
    fn autocommit_statement_that_fails_to_execute_ends_the_default_transaction() {
        // begin, alloc, describe(INSERT); execute e pedido de contagem com erro; rollback; free; sentinela
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response_buf(0, &describe_of(ISC_INFO_SQL_STMT_INSERT), &[]));
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &[])); // rollback
        bytes.extend(response(0, &[])); // free_statement do Drop
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        {
            let mut stmt = conn.prepare("INSERT INTO T VALUES (1)").unwrap();
            assert!(stmt.query(()).is_err());
        }
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9);
    }

    #[test]
    fn pending_work_and_held_snapshot_are_never_rolled_back_by_automatic_cleanup() {
        let conn = connection(Vec::new()); // servidor mudo: qualquer ida ao servidor travaria
        conn.test_set_default(11);
        conn.mark_dirty();
        conn.release_default_if_clean();
        assert_eq!(conn.test_default_handle(), 11, "trabalho pendente nao e desfeito sozinho");
        // sem trabalho pendente: desfaz
        let mut bytes = response(0, &[]);
        bytes.extend(response(9, &[]));
        let conn = connection(bytes);
        conn.test_set_default(11);
        conn.release_default_if_clean();
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9);
    }

    #[test]
    fn held_snapshot_survives_autocommit_statements_until_an_explicit_commit() {
        use crate::transaction::TransactionOptions;
        let tpb = WireProtocol::tpb(&TransactionOptions::snapshot_read_only());
        assert!(tpb.contains(&ISC_TPB_CONCURRENCY) && tpb.contains(&ISC_TPB_READ));
        assert!(!tpb.contains(&ISC_TPB_WRITE));
        // begin(11) do hold; exec_immediate ok; (nenhum commit); commit explicito; sentinela
        let mut bytes = response(11, &[]);
        bytes.extend(response(0, &[]));
        bytes.extend(response(0, &[]));
        bytes.extend(response(9, &[]));
        let mut conn = connection(bytes);
        conn.hold_snapshot().unwrap();
        assert_eq!(conn.test_default_handle(), 11);
        conn.execute_batch("SELECT 1 FROM RDB$DATABASE").unwrap();
        assert_eq!(conn.test_default_handle(), 11, "autocommit encerrou o snapshot mantido");
        conn.release_default_if_clean(); // snapshot mantido: no-op
        assert_eq!(conn.test_default_handle(), 11);
        conn.commit().unwrap();
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9);
    }

    #[test]
    fn statement_reports_unknown_row_count_as_none_not_zero() {
        // UPDATE executa, o pedido de contagem falha: affected_rows() = None; rowcount() = 0
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response_buf(0, &describe_of(ISC_INFO_SQL_STMT_UPDATE), &[]));
        bytes.extend(response(0, &[]));
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &[])); // commit
        let mut conn = connection(bytes);
        let mut stmt = conn.prepare("UPDATE T SET A=1").unwrap();
        stmt.query(()).unwrap();
        assert_eq!(stmt.affected_rows(), None);
        assert_eq!(stmt.rowcount(), 0);
    }


    /// Describe com uma coluna SMALLINT e o tipo de statement dado (procedure/RETURNING = 8,
    /// SELECT = 1, SELECT FOR UPDATE = 12).
    fn describe_with_column(stmt_type: u32) -> Vec<u8> {
        let item = |tag: u8, value: u32| {
            let mut v = vec![tag, 4, 0];
            v.extend(value.to_le_bytes());
            v
        };
        let mut buf = item(ISC_INFO_SQL_STMT_TYPE, stmt_type);
        buf.push(ISC_INFO_SQL_SELECT);
        buf.push(ISC_INFO_SQL_DESCRIBE_VARS);
        buf.extend(4u16.to_le_bytes());
        buf.extend(1u32.to_le_bytes());
        buf.extend(item(ISC_INFO_SQL_SQLDA_SEQ, 1));
        buf.extend(item(ISC_INFO_SQL_TYPE, 501)); // SMALLINT que aceita NULL
        buf.extend(item(ISC_INFO_SQL_LENGTH, 2));
        buf.push(ISC_INFO_SQL_DESCRIBE_END);
        buf.push(ISC_INFO_END);
        buf
    }

    fn sql_response_row(value: u32) -> Vec<u8> {
        let mut v = 78u32.to_be_bytes().to_vec(); // op_sql_response
        v.extend(1u32.to_be_bytes());
        v.extend([0u8; 4]); // bitmap de NULL
        v.extend(value.to_be_bytes());
        v
    }

    #[test]
    fn a_write_that_returns_a_row_is_pending_work_and_survives_unrelated_cleanup() {
        // procedure que grava e devolve uma linha, via prepare_no_autocommit, executada e descartada;
        // depois um statement comum e preparado e descartado sem executar; o commit tem de confirmar.
        let mut bytes = response(11, &[]); // begin
        bytes.extend(response(5, &[])); // alloc
        bytes.extend(response_buf(0, &describe_with_column(ISC_INFO_SQL_STMT_EXEC_PROCEDURE), &[]));
        bytes.extend(sql_response_row(7)); // execute2: linha
        bytes.extend(response(0, &[])); //            e a resposta final
        bytes.extend(response(0, &[])); // free_statement (Drop da procedure)
        bytes.extend(response(5, &[])); // alloc do statement comum
        bytes.extend(response_buf(0, &describe_of(ISC_INFO_SQL_STMT_INSERT), &[]));
        bytes.extend(response(0, &[])); // free_statement (Drop do comum)
        bytes.extend(response(0, &[])); // commit explicito
        bytes.extend(response(9, &[])); // sentinela
        let mut conn = connection(bytes);
        {
            let mut procedure = conn.prepare_no_autocommit("EXECUTE PROCEDURE P").unwrap();
            let rows = procedure.query(()).unwrap();
            assert_eq!(rows.count(), 1);
        }
        assert!(conn.dirty.get(), "gravacao que devolve linha nao marcou trabalho pendente");
        drop(conn.prepare("INSERT INTO T VALUES (1)").unwrap());
        assert_eq!(conn.test_default_handle(), 11, "o descarte desfez a gravacao pendente");
        conn.commit().unwrap();
        assert_eq!(conn.test_default_handle(), -1);
        assert_eq!(conn.wp.borrow_mut().op_response().unwrap().0, 9, "o commit nao foi enviado");
    }

    #[test]
    fn without_autocommit_every_execution_is_pending_work_select_included() {
        let fetch_end = || {
            let mut v = 66u32.to_be_bytes().to_vec(); // op_fetch_response
            v.extend(100u32.to_be_bytes()); // fim do cursor
            v.extend(0u32.to_be_bytes());
            v
        };
        for stmt_type in [ISC_INFO_SQL_STMT_SELECT, ISC_INFO_SQL_STMT_SELECT_FOR_UPD] {
            let mut bytes = response(11, &[]);
            bytes.extend(response(5, &[]));
            bytes.extend(response_buf(0, &describe_with_column(stmt_type), &[]));
            bytes.extend(response(0, &[])); // execute
            bytes.extend(fetch_end());
            bytes.extend(response(0, &[])); // free_statement DSQL_CLOSE
            bytes.extend(response(0, &[])); // free_statement do Drop
            let mut conn = connection(bytes);
            {
                let mut stmt = conn.prepare_no_autocommit("SELECT A FROM T").unwrap();
                assert_eq!(stmt.query(()).unwrap().count(), 0);
            }
            assert!(conn.dirty.get(), "stmt_type {stmt_type}");
        }
    }

    #[test]
    fn with_autocommit_a_select_is_not_pending_work() {
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response_buf(0, &describe_with_column(ISC_INFO_SQL_STMT_SELECT), &[]));
        bytes.extend(response(0, &[])); // execute
        let mut v = 66u32.to_be_bytes().to_vec(); // op_fetch_response, fim do cursor
        v.extend(100u32.to_be_bytes());
        v.extend(0u32.to_be_bytes());
        bytes.extend(v);
        bytes.extend(response(0, &[])); // free_statement DSQL_CLOSE
        bytes.extend(response(0, &[])); // commit do autocommit
        bytes.extend(response(0, &[])); // free_statement do Drop
        let mut conn = connection(bytes);
        {
            let mut stmt = conn.prepare("SELECT A FROM T").unwrap();
            assert_eq!(stmt.query(()).unwrap().count(), 0);
        }
        assert!(!conn.dirty.get());
        assert_eq!(conn.test_default_handle(), -1, "autocommit encerra a transacao padrao");
    }

    #[test]
    fn a_failed_lazy_allocate_consumes_the_orphan_prepare_response() {
        let mut bytes = response(11, &[]); // begin
        bytes.extend(response(0, &gds_error())); // allocate: erro SQL
        bytes.extend(response(0, &gds_error())); // prepare orfao (handle -1)
        bytes.extend(response(7, &[])); // rollback da limpeza automatica do prepare que falhou
        bytes.extend(response(9, &[])); // sentinela: a proxima resposta do fio
        let mut conn = connection(bytes);
        conn.wp.borrow_mut().accept_type = PTYPE_LAZY_SEND;
        assert!(conn.prepare("SELECT 1 FROM T").is_err());
        let mut wp = conn.wp.borrow_mut();
        assert!(!wp.channel_failed());
        assert_eq!(wp.op_response().unwrap().0, 9, "resposta orfa do prepare ficou no fio");
    }

    #[test]
    fn a_lazy_cleanup_error_does_not_lose_the_transaction_handle() {
        let mut bytes = response(0, &gds_error()); // limpeza lazy pendente com erro
        bytes.extend(response(11, &[])); // begin
        let conn = connection(bytes);
        conn.wp.borrow_mut().lazy_response_count = 1;
        assert_eq!(conn.default_trans().unwrap(), 11);
        assert_eq!(conn.test_default_handle(), 11);
    }

}
