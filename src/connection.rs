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
use super::statement::Statement;
use super::transaction::*;
use super::wireprotocol::*;
use super::xsqlvar::XSQLVar;
use super::*;

pub struct Connection {
    wp: RefCell<WireProtocol>,
    trans_handle: i32, // transaction for operating from connection methods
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

        wp.op_transaction(true)?;
        let (trans_handle, _, _) = wp.op_response()?;

        Ok(Connection {
            wp: RefCell::new(wp),
            trans_handle,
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

        let page_size: u32 = conn_options["page_size"].parse().unwrap();

        wp.op_create(
            &conn_params.db_name,
            &conn_params.username,
            &conn_params.password,
            &conn_options["role"],
            page_size,
        )?;
        let (db_handle, _, _) = wp.op_response()?;
        wp.db_handle = db_handle;

        wp.op_transaction(true)?;
        let (trans_handle, _, _) = wp.op_response()?;

        Ok(Connection {
            wp: RefCell::new(wp),
            trans_handle,
            conn_params,
            conn_options,
        })
    }

    pub(crate) fn _execute_batch(&mut self, query: &str, trans_handle: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_exec_immediate(trans_handle, query)?;
        wp.op_response()?;

        // commit automatically
        wp.op_commit_retaining(trans_handle)?;
        wp.op_response_end()?;

        Ok(())
    }

    pub fn execute_batch(&mut self, query: &str) -> Result<(), Error> {
        self._execute_batch(query, self.trans_handle)
    }

    pub(crate) fn _execute<P: Params>(
        &mut self,
        query: &str,
        params: P,
        trans_handle: i32,
    ) -> Result<(), Error> {
        let mut stmt = {
            let mut wp = self.wp.borrow_mut();
            wp.op_allocate_statement()?;

            let mut stmt_handle = if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND {
                wp.lazy_response_count += 1;
                -1
            } else {
                let (stmt_handle, _, _) = wp.op_response()?;
                stmt_handle
            };

            wp.op_prepare_statement(stmt_handle, trans_handle, query)?;
            if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND && wp.lazy_response_count > 0 {
                wp.lazy_response_count -= 1;
                let (h, _, _) = wp.op_response()?;
                stmt_handle = h;
            }
            let (_, buf, _) = wp.op_response()?;
            let (stmt_type, xsqlda) = wp.parse_xsqlda(&buf, stmt_handle)?;

            Statement::new(self, trans_handle, stmt_handle, stmt_type, xsqlda, true)
        };

        stmt.execute(params)?;

        Ok(())
    }

    pub fn execute<P: Params>(&mut self, query: &str, params: P) -> Result<(), Error> {
        self._execute(query, params, self.trans_handle)
    }

    pub(crate) fn _commit(&self, trans_handle: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_commit_retaining(trans_handle)?;
        wp.op_response_end()?;
        Ok(())
    }

    /// Commit and finalize the transaction (for Transaction struct)
    pub(crate) fn _commit_final(&self, trans_handle: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_commit(trans_handle)?;
        wp.op_response_end()?;
        Ok(())
    }

    pub fn commit(&self) -> Result<(), Error> {
        self._commit(self.trans_handle)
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

    pub(crate) fn _rollback(&mut self, trans_handle: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_rollback_retaining(trans_handle)?;
        wp.op_response_end()?;
        Ok(())
    }

    /// Rollback and finalize the transaction (for Transaction struct)
    pub(crate) fn _rollback_final(&mut self, trans_handle: i32) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_rollback(trans_handle)?;
        wp.op_response_end()?;
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<(), Error> {
        self._rollback(self.trans_handle)
    }

    pub fn _prepare(&mut self, query: &str, trans_handle: i32, autocommit: bool) -> Result<Statement<'_>, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_allocate_statement()?;

        let mut stmt_handle = if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND {
            wp.lazy_response_count += 1;
            -1
        } else {
            let (stmt_handle, _, _) = wp.op_response()?;
            stmt_handle
        };

        wp.op_prepare_statement(stmt_handle, trans_handle, query)?;
        if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND && wp.lazy_response_count > 0 {
            wp.lazy_response_count -= 1;
            let (h, _, _) = wp.op_response()?;
            stmt_handle = h;
        }
        let (_, _, buf) = wp.op_response()?;
        let (stmt_type, xsqlda) = wp.parse_xsqlda(&buf, stmt_handle)?;

        Ok(Statement::new(
            self,
            trans_handle,
            stmt_handle,
            stmt_type,
            xsqlda,
            autocommit,
        ))
    }

    pub fn prepare(&mut self, query: &str) -> Result<Statement<'_>, Error> {
        self._prepare(query, self.trans_handle, true)
    }

    /// Prepare a statement without autocommit (for use in transactions)
    pub fn prepare_no_autocommit(&mut self, query: &str) -> Result<Statement<'_>, Error> {
        self._prepare(query, self.trans_handle, false)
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
        _stmt_type: u32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
    ) -> Result<usize, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_execute(stmt_handle, trans_handle, params)?;
        wp.op_response()?;
        // Skip rowcount for all statement types — saves 1 network round-trip per statement.
        // For INSERT/UPDATE/DELETE this eliminates op_info_sql + op_response per row,
        // which saves ~28s on 307K INSERTs during data pump.
        Ok(0)
    }

    /// Pipeline execute+fetch: sends both ops before reading any response.
    /// Saves 1 network round-trip per SELECT query.
    pub(crate) fn _execute_and_fetch(
        &self,
        trans_handle: i32,
        stmt_handle: i32,
        params: &[(Vec<u8>, Vec<u8>, bool)],
        blr: &Vec<u8>,
        xsqlda: &[XSQLVar],
    ) -> Result<(Vec<Vec<CellValue>>, bool), Error> {
        let mut wp = self.wp.borrow_mut();
        // Send both ops before reading any response
        wp.op_execute(stmt_handle, trans_handle, params)?;
        wp.op_fetch(stmt_handle, blr)?;
        // Read execute response first
        wp.op_response()?;
        // Then read fetch response
        wp.op_fetch_response(xsqlda)
    }

    pub(crate) fn _fetch(
        &self,
        stmt_handle: i32,
        blr: &Vec<u8>,
        xsqlda: &[XSQLVar],
    ) -> Result<(Vec<Vec<CellValue>>, bool), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_fetch(stmt_handle, &blr)?;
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
