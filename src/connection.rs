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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::conn_params::ConnParams;
use super::error::Error;
use super::params::Params;
use super::statement::{BatchEnd, BoundParam, DSQL_CLOSE, DSQL_DROP, Statement, StatementState};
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
    /// Ligado pela versao assincrona quando largam a operacao em curso.
    interrupted: std::cell::RefCell<Arc<AtomicBool>>,
    /// Erro do comando em curso que deixou aberta a transacao padrao, com o trabalho de outro.
    failure: std::cell::RefCell<Option<String>>,
    /// O mesmo erro, depois que se perdeu com a future largada. Ate chegar a alguem pelo `commit`, ou
    /// ate o `rollback`, nada mais roda na transacao padrao.
    unseen: std::cell::RefCell<Option<String>>,
    conn_params: ConnParams,
    conn_options: HashMap<String, String>,
}

impl Connection {
    pub fn connect(conn_string: &str) -> Result<Connection, Error> {
        let (conn_params, conn_options) = ConnParams::from_url(conn_string)?;
        Self::open(conn_params, conn_options, false, |_| ())
    }

    pub fn create_database(conn_string: &str) -> Result<Connection, Error> {
        let (conn_params, conn_options) = ConnParams::from_url(conn_string)?;
        Self::open(conn_params, conn_options, true, |_| ())
    }

    /// Liga ao banco (ou o cria). `connected` recebe o socket assim que o TCP abre, antes da
    /// autenticacao: quem o guarda consegue interromper o resto.
    pub(crate) fn open(
        mut conn_params: ConnParams,
        conn_options: HashMap<String, String>,
        create: bool,
        connected: impl FnOnce(&Arc<std::net::TcpStream>),
    ) -> Result<Connection, Error> {
        let mut wp = WireProtocol::new(&conn_params, &conn_options)?;
        connected(wp.stream());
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

        let ConnParams { db_name, username, password, .. } = &conn_params;
        if create {
            // Ja validado em ConnParams::from_url; sem unwrap mesmo assim.
            let page_size: u32 = conn_options["page_size"].parse().map_err(|_| {
                crate::error::UrlError::InvalidValue("page_size".to_string(), conn_options["page_size"].clone())
            })?;
            wp.op_create(db_name, username, password, &conn_options["role"], page_size)?;
        } else {
            wp.op_attach(db_name, username, password, &conn_options["role"])?;
        }
        let (db_handle, _, _) = wp.op_response()?;
        wp.db_handle = db_handle;
        // A senha so serve ate aqui; a Connection nao a usa de novo.
        utils::wipe_string(&mut conn_params.password);
        Ok(Self::assemble(wp, conn_params, conn_options))
    }

    fn assemble(wp: WireProtocol, conn_params: ConnParams, conn_options: HashMap<String, String>) -> Connection {
        Connection {
            wp: RefCell::new(wp),
            trans_handle: std::cell::Cell::new(-1),
            dirty: std::cell::Cell::new(false),
            held: std::cell::Cell::new(false),
            interrupted: Default::default(),
            failure: Default::default(),
            unseen: Default::default(),
            conn_params,
            conn_options,
        }
    }

    /// Quem pediu a operacao em curso desistiu dela? Conferido entre lotes, entre linhas e antes do
    /// commit do autocommit, nunca no meio de uma resposta.
    pub(crate) fn check_interrupt(&self) -> Result<(), Error> {
        if self.interrupted.borrow().load(Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "operacao abandonada").into());
        }
        Ok(())
    }

    /// Transacao padrao, aberta agora se ainda nao ha (READ COMMITTED + REC_VERSION).
    pub(crate) fn default_trans(&self) -> Result<i32, Error> {
        self.check_unseen()?;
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

    /// Um comando com autocommit vai entrar na transacao padrao. Sobre o trabalho por confirmar de
    /// outro nao da para desfazer so este: largado, ou nem e enviado, ou vai ate o fim e confirma os
    /// dois, como faria sem ser largado. O snapshot mantido so le: pode ser largado a qualquer hora.
    pub(crate) fn join_pending_work(&self) -> Result<(), Error> {
        if self.dirty.get() && !self.held.get() {
            self.check_interrupt()?;
            self.interrupted.take();
        }
        Ok(())
    }

    /// Um comando com autocommit falhou: a transacao padrao e desfeita, se era so dele. Senao fica
    /// aberta, talvez com parte do que ele gravou, e quem chamou decide.
    pub(crate) fn autocommit_failed(&self, error: &Error) {
        let given_up = matches!(error, Error::IoError(e) if e.kind() == std::io::ErrorKind::Interrupted);
        if self.has_pending_work() && !given_up && self.unseen.borrow().is_none() {
            self.failure.replace(Some(error.to_string()));
        }
        self.release_default_if_clean();
    }

    fn check_unseen(&self) -> Result<(), Error> {
        let unseen = self.unseen.borrow();
        let Some(failure) = unseen.as_ref().filter(|_| !self.is_broken()) else { return Ok(()) };
        let message = format!("um comando largado falhou nesta transacao, que segue aberta (commit ou rollback): {failure}");
        Err(Error::FirebirdError(super::error::FirebirdError::new(&message, 0)))
    }

    /// `commit` da versao assincrona e se ele devolveu o erro que ninguem viu: quem o receber chama
    /// [`Self::failure_was_seen`].
    pub(crate) fn commit_or_tell(&self) -> (Result<(), Error>, bool) {
        (self.commit(), self.unseen.borrow().is_some())
    }

    pub(crate) fn failure_was_seen(&self) {
        self.unseen.take();
    }

    /// Comeca um comando de quem pode larga-lo no meio, avisando por `interrupted`.
    pub(crate) fn begin_interruptible(&self, interrupted: Arc<AtomicBool>) {
        self.interrupted.replace(interrupted);
        self.failure.take();
    }

    pub(crate) fn end_interruptible(&self) {
        self.interrupted.take();
    }

    /// Ninguem viu como acabou o ultimo comando. O erro, se deixou a transacao aberta, fica para o
    /// proximo `commit`, que senao confirmaria sem aviso o que o comando gravou antes de falhar.
    pub(crate) fn result_was_lost(&self) {
        if let Some(failure) = self.failure.take() {
            self.unseen.replace(Some(failure));
        }
    }

    /// Fim de um statement com autocommit na transacao padrao: confirma e encerra, exceto se for
    /// o snapshot mantido.
    pub(crate) fn finish_autocommit(&self) -> Result<(), Error> {
        if self.held.get() {
            return Ok(());
        }
        self.check_interrupt()?;
        self.end_default(true)
    }

    pub(crate) fn mark_dirty(&self) {
        self.dirty.set(true);
    }

    /// Trabalho de outros statements na transacao padrao, ou snapshot mantido: ela nao e so do
    /// statement que esta executando.
    pub(crate) fn has_pending_work(&self) -> bool {
        self.dirty.get() || self.held.get()
    }

    /// Caminho de erro/descarte de um statement com autocommit: se a transacao padrao esta aberta
    /// e SEM trabalho pendente (nem snapshot mantido), desfaz-a para a conexao nao ficar ociosa com
    /// ela aberta.
    pub(crate) fn release_default_if_clean(&self) {
        if self.trans_handle.get() < 0 || self.has_pending_work() || self.is_broken() {
            return;
        }
        self.wp.borrow_mut().begin_leftovers();
        self.undo_default();
    }

    fn undo_default(&self) {
        if self.undo(self.trans_handle.get()) {
            self.default_ended();
        }
    }

    fn default_ended(&self) {
        self.trans_handle.set(-1);
        self.held.set(false);
        self.dirty.set(false);
        self.unseen.take();
    }

    /// Rollback que ninguem pediu, com o prazo ja escolhido; `true` = a transacao acabou. Recusado,
    /// ninguem mais a encerraria: a conexao e inutilizada, e ao solta-la o servidor desfaz.
    fn undo(&self, trans_handle: i32) -> bool {
        let mut wp = self.wp.borrow_mut();
        let ended = match wp.op_rollback(trans_handle).and_then(|_| wp.op_response_end()) {
            Ok(_) => true,
            Err(Error::FirebirdError(_)) => wp.unknown_transaction,
            Err(_) => false,
        };
        if !ended {
            wp.mark_channel_failed();
        }
        wp.end_cleanup();
        ended
    }

    /// Ao devolver ao pool: o que sobrou na transacao padrao e abandonado (rollback).
    pub(crate) fn reset_default_for_pool(&self) {
        if self.trans_handle.get() < 0 || self.is_broken() {
            return;
        }
        self.wp.borrow_mut().begin_cleanup();
        self.undo_default();
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        wire: WireProtocol,
        conn_params: ConnParams,
        conn_options: HashMap<String, String>,
    ) -> Connection {
        Self::assemble(wire, conn_params, conn_options)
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

    /// Encerra a transacao padrao (commit ou rollback final, sem retaining). Sem transacao: nada. O
    /// commit antes devolve o erro que ninguem viu.
    fn end_default(&self, commit: bool) -> Result<(), Error> {
        let handle = self.trans_handle.get();
        if handle < 0 {
            return Ok(());
        }
        if commit {
            self.check_unseen()?;
        }
        let mut wp = self.wp.borrow_mut();
        if commit {
            wp.op_commit(handle)?;
        } else {
            wp.op_rollback(handle)?;
        }
        wp.op_response_end()?;
        self.default_ended();
        Ok(())
    }

    /// `trans`: `Some(handle)` = transacao explicita (nunca confirmada aqui); `None` = a padrao
    /// da conexao, confirmada e encerrada ao fim (autocommit).
    pub(crate) fn _execute_batch(&self, query: &str, trans: Option<i32>) -> Result<(), Error> {
        let handle = match trans {
            Some(h) => h,
            None => {
                self.join_pending_work()?;
                self.default_trans()?
            }
        };
        let executed = {
            let mut wp = self.wp.borrow_mut();
            wp.op_exec_immediate(handle, query)
                .and_then(|_| wp.op_response().map(|_| ()))
        };
        if trans.is_some() {
            return executed;
        }
        // Commit recusado: sem o rollback, o que foi gravado iria no commit do proximo comando.
        let ended = executed.and_then(|_| self.finish_autocommit());
        if let Err(e) = &ended {
            self.autocommit_failed(e);
        }
        ended
    }

    pub fn execute_batch(&mut self, query: &str) -> Result<(), Error> {
        self._execute_batch(query, None)
    }

    /// Dentro de transacao explicita nunca confirma sozinho; na padrao, autocommit.
    pub(crate) fn _execute(&self, query: &str, params: Vec<BoundParam>, trans: Option<i32>) -> Result<(), Error> {
        let mut state = self.prepare_state(query, trans, trans.is_none())?;
        let result = state.query(self, Ok(params));
        state.release(self);
        result.map(|_| ())
    }

    /// Linhas por pedido. O servidor le por conta propria mais um lote do mesmo tamanho depois de
    /// responder: um pedido maior travaria mais registros adiante, ou pularia mais numeros da sequencia.
    fn rows_per_fetch(&self, query: &str) -> u32 {
        let size = self.wp.borrow().fetch_size;
        if size > MAX_ROWS_WITH_EFFECT && has_effect_when_read(query) { MAX_ROWS_WITH_EFFECT } else { size }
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
        let described = wp.op_response().and_then(|(_, _, buf)| wp.parse_xsqlda(&buf, stmt_handle));
        if described.is_err() && !wp.channel_failed() {
            // O servidor guarda o statement alocado mesmo sem conseguir prepara-lo.
            if (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND {
                wp.pack_free_statement(stmt_handle, DSQL_DROP); // vai com o proximo pedido
                wp.lazy_response_count += 1;
            } else {
                drop(wp);
                self._free_statement(stmt_handle, DSQL_DROP);
            }
        }
        described.map(|(stmt_type, xsqlda)| (stmt_handle, stmt_type, xsqlda))
    }

    pub fn execute<P: Params>(&mut self, query: &str, params: P) -> Result<(), Error> {
        self._execute(query, params.__bind()?, None)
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

    pub(crate) fn prepare_state(&self, query: &str, trans: Option<i32>, autocommit: bool) -> Result<StatementState, Error> {
        let trans_handle = match trans {
            Some(h) => h,
            None => self.default_trans()?,
        };
        match self.prepare_wire(query, trans_handle) {
            Ok((stmt_handle, stmt_type, xsqlda)) => {
                let rows = self.rows_per_fetch(query);
                Ok(StatementState::new(trans, stmt_handle, stmt_type, xsqlda, autocommit, rows))
            }
            Err(e) => {
                // Prepare que falha nao deixa a transacao padrao aberta.
                if trans.is_none() {
                    self.release_default_if_clean();
                }
                Err(e)
            }
        }
    }

    pub fn _prepare(&mut self, query: &str, trans: Option<i32>, autocommit: bool) -> Result<Statement<'_>, Error> {
        let state = self.prepare_state(query, trans, autocommit)?;
        Ok(Statement::new(self, state))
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
    ) -> Result<Batch, Error> {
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

    pub(crate) fn _read_rows(&self, trans_handle: i32, xsqlda: &[XSQLVar], inline_room: usize) -> Result<Batch, Error> {
        self.wp.borrow_mut().op_fetch_response(trans_handle, xsqlda, inline_room)
    }

    #[cfg(test)]
    pub(crate) fn test_negotiated(&self) -> (i32, u32) {
        let wp = self.wp.borrow();
        (wp.protocol_version, wp.accept_type)
    }

    /// Apaga o banco (de teste) a que esta conexao esta ligada.
    #[cfg(test)]
    pub(crate) fn test_drop_database(self) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_drop_database()?;
        let answer = wp.op_response().map(|_| ());
        wp.mark_channel_failed(); // a conexao acabou junto com o banco
        answer
    }

    #[cfg(test)]
    pub(crate) fn test_write_segments(&self, trans_handle: i32, segments: &[&[u8]]) -> Result<Vec<u8>, Error> {
        self.wp.borrow_mut().test_write_segments(trans_handle, segments)
    }

    #[cfg(test)]
    pub(crate) fn test_set_protocol(&self, version: i32) {
        self.wp.borrow_mut().protocol_version = version;
    }

    /// O servidor passa a responder a cada pedido.
    #[cfg(test)]
    pub(crate) fn test_no_lazy(&self) {
        self.wp.borrow_mut().accept_type = PTYPE_BATCH_SEND;
    }

    /// Ha uma resposta adiada por ler.
    #[cfg(test)]
    pub(crate) fn test_add_lazy_response(&self) {
        self.wp.borrow_mut().lazy_response_count += 1;
    }

    /// A conexao esta inutilizada (falha de I/O ou de protocolo)? Quem a guarda (pool) a descarta.
    pub fn is_broken(&self) -> bool {
        self.wp.borrow().channel_failed()
    }

    pub(crate) fn _fetch(
        &self,
        trans_handle: i32,
        stmt_handle: i32,
        rows: u32,
        xsqlda: &[XSQLVar],
        inline_room: usize,
    ) -> Result<Batch, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.op_fetch(stmt_handle, &[], rows)?;
        wp.op_fetch_response(trans_handle, xsqlda, inline_room)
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
        let lazy = (wp.accept_type & PTYPE_MASK) == PTYPE_LAZY_SEND;
        if !lazy {
            wp.begin_cleanup();
        }
        // Silently ignore errors during cleanup - Drop implementations should never panic
        if let Ok(()) = wp.op_free_statement(stmt_handle, drop_type) {
            if lazy {
                wp.lazy_response_count += 1;
            } else {
                let _ = wp.op_response();
            }
        }
        if !lazy {
            wp.end_cleanup();
        }
    }

    // methods for `execute_many`

    pub(crate) fn has_native_batch(&self) -> bool {
        self.wp.borrow().protocol_version >= 16
    }

    pub(crate) fn _open_batch(&self, stmt_handle: i32, blr: &[u8], length: usize, open: &mut bool) -> Result<(), Error> {
        self.wp.borrow_mut().open_batch(stmt_handle, blr, length, open)
    }

    pub(crate) fn _execute_batch_group(
        &self,
        stmt_handle: i32,
        trans_handle: i32,
        rows: std::ops::Range<usize>,
        per_packet: usize,
        executing: &mut bool,
        append_message: impl Fn(usize, &mut Vec<u8>),
    ) -> Result<BatchState, Error> {
        let mut wp = self.wp.borrow_mut();
        wp.execute_batch_group(stmt_handle, trans_handle, rows, per_packet, executing, append_message)
    }

    /// Solta o lote aberto em `stmt_handle`, se ha um, e encerra a transacao padrao como `how`
    /// manda, num envio so. Devolve a falha ao soltar e o resultado do encerramento. Rollback
    /// recusado inutiliza a conexao: soltar o canal faz o servidor desfazer.
    pub(crate) fn end_batch(&self, stmt_handle: Option<i32>, how: BatchEnd) -> (Option<Error>, Result<(), Error>) {
        let trans = self.trans_handle.get();
        let mut wp = self.wp.borrow_mut();
        let nothing_to_end = if how == BatchEnd::Keep { stmt_handle.is_none() } else { trans < 0 };
        if wp.channel_failed() || nothing_to_end {
            return (None, Ok(()));
        }
        if let Some(stmt_handle) = stmt_handle {
            wp.pack_batch_release(stmt_handle);
        }
        if how == BatchEnd::Rollback {
            wp.begin_leftovers();
        }
        let asked = match how {
            BatchEnd::Commit => wp.op_commit(trans),
            BatchEnd::Rollback => wp.op_rollback(trans),
            // So para puxar a resposta do lote solto, que o servidor adia.
            BatchEnd::Keep => wp.op_info_database(&[ISC_INFO_END]),
        };
        if let Err(e) = asked {
            return (None, Err(e));
        }
        let released = stmt_handle.and_then(|_| wp.op_response().err());
        if wp.channel_failed() {
            return (None, released.map_or(Ok(()), Err));
        }
        let ended = wp.op_response().map(|_| ());
        wp.end_cleanup();
        if how == BatchEnd::Rollback && ended.is_err() {
            wp.mark_channel_failed();
        } else if how != BatchEnd::Keep && ended.is_ok() {
            self.default_ended();
        }
        (released, ended)
    }

    // methods for Transaction
    /// Transacao solta sem commit nem rollback.
    pub(crate) fn drop_transaction(&self, trans_handle: i32) {
        // Canal que ja falhou: nada a enviar nem a esperar (antes: mais um prazo inteiro).
        if self.is_broken() {
            return;
        }
        self.wp.borrow_mut().begin_cleanup();
        self.undo(trans_handle);
    }

    /// Desliga do servidor e espera a resposta. A conexao acaba aqui, com ou sem ela.
    pub(crate) fn detach(&self) -> Result<(), Error> {
        let mut wp = self.wp.borrow_mut();
        wp.begin_leftovers();
        let answer = wp.op_detach().and_then(|_| wp.op_response().map(|_| ()));
        wp.mark_channel_failed();
        answer
    }

    /// Nada mais e enviado por esta conexao: ao solta-la o socket so fecha.
    pub(crate) fn mark_broken(&self) {
        self.wp.borrow_mut().mark_channel_failed();
    }

    #[cfg(test)]
    pub(crate) fn with_stream(&self, use_it: impl FnOnce(&Arc<std::net::TcpStream>)) {
        use_it(self.wp.borrow().stream());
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

/// Avaliar as linhas deste SQL muda alguma coisa no banco ou na sessao: trava registro, avanca sequencia...
/// Olha palavra por palavra, tambem em comentario e texto: na duvida, so pede menos linhas por vez.
fn has_effect_when_read(query: &str) -> bool {
    const WORDS: [&str; 9] = [
        "LOCK", "UPDATE", "NEXT", "GEN_ID", "EXECUTE", "RDB$SET_CONTEXT", "RDB$PROFILER", "RDB$BLOB_UTIL", "BLOB_APPEND",
    ];
    query
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .any(|word| WORDS.iter().any(|w| word.eq_ignore_ascii_case(w)))
}

#[cfg(test)]
pub(crate) mod tests_tx {
    use super::*;
    use crate::wireprotocol::fluxo_de_fio::{gds_error, response, response_buf, wire};
    use std::time::{Duration, Instant};

    /// Conexao com um servidor que nunca responde a nada.
    pub(crate) fn mute_connection() -> Connection {
        let mut wp = crate::wireprotocol::fluxo_de_fio::mute_wire(Vec::new(), 5);
        wp.protocol_version = 13;
        let (params, options) = ConnParams::from_url("firebird://u:p@h/db").unwrap();
        Connection::for_test(wp, params, options)
    }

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
        let conn = connection(bytes);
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
    pub(crate) fn describe_one_column(stmt_type: u32, sqltype: u32, sqllen: u32) -> Vec<u8> {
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
        fetch_rows_request(blr, DEFAULT_FETCH_SIZE)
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
    /// execucao; SQL que trava registro ou avanca sequencia ao ser lido nunca passa de 400.
    #[test]
    fn the_fetch_size_option_and_the_descriptor_only_on_the_first_request() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        for (sql, rows) in [
            (SELECT, 1000),
            ("SELECT BLOCK, DATA_UPDATE, NEXT_ID FROM T", 1000),
            ("SELECT C FROM T WITH lock", 400),
            ("SELECT C FROM T FOR UPDATE", 400),
            ("SELECT gen_id(S, 1) FROM T", 400),
            ("SELECT NEXT /* x */ VALUE FOR S FROM T", 400),
        ] {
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

    // ---- query_each ----

    use crate::QueryEnd;
    use std::ops::ControlFlow::{Break, Continue};

    fn rows(values: &[i32]) -> Vec<u8> {
        values.iter().flat_map(|n| integer_row(*n)).collect()
    }
    fn end(rows: usize, finished: bool) -> QueryEnd {
        QueryEnd { rows, finished }
    }
    fn ok(n: usize) -> Vec<u8> {
        join(&vec![response(0, &[]); n])
    }
    /// Consulta com autocommit de uma coluna inteira; `answer` responde ao execute + 1o pedido.
    fn each_steps(answer: Vec<u8>, rest: Vec<Step>) -> Vec<Step> {
        let mut steps = autocommit_select_steps(SELECT);
        steps.push(Step::Expect(join(&[execute_request(TRANS), fetch_request(&one_column_blr(SQL_TYPE_LONG, 4))])));
        steps.push(Step::Send(join(&[response(0, &[]), answer])));
        steps.extend(rest);
        steps.push(Step::Expect(free_request(2)));
        steps
    }
    /// Roda `query_each` nesse roteiro e devolve o que ela devolveu e as linhas entregues.
    fn run_each(
        steps: Vec<Step>,
        mut on_row: impl FnMut(i32) -> Result<std::ops::ControlFlow<()>, Error>,
    ) -> (Result<QueryEnd, Error>, Vec<i32>, Option<usize>) {
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        let mut seen = Vec::new();
        let (result, affected) = {
            let mut stmt = conn.prepare(SELECT).unwrap();
            let result = stmt.query_each((), |row| {
                let n = row.get(0)?;
                seen.push(n);
                on_row(n)
            });
            (result, stmt.affected_rows())
        };
        assert_eq!(conn.test_default_handle(), -1, "transacao padrao ficou aberta");
        assert!(!conn.is_broken());
        drop(conn);
        server.verify();
        (result, seen, affected)
    }
    fn user_error() -> Error {
        Error::PoolError("da funcao".to_owned())
    }
    fn close_and(op: u32) -> Vec<Step> {
        vec![Step::Expect(join(&[free_request(1), end_request(op)])), Step::Send(ok(2))]
    }

    #[test]
    fn query_each_delivers_every_batch_in_order_and_commits() {
        let more = vec![Step::Expect(fetch_request(&[])), Step::Send(join(&[rows(&[3]), row_header(100, 0)]))];
        let steps = each_steps(join(&[rows(&[1, 2]), row_header(0, 0)]), [more, close_and(OP_COMMIT)].into_iter().flatten().collect());
        let (result, seen, affected) = run_each(steps, |_| Ok(Continue(())));
        assert_eq!((result.unwrap(), seen, affected), (end(3, true), vec![1, 2, 3], Some(3)));
    }

    /// Parar no meio: nada mais e pedido, o cursor e fechado e a transacao confirmada.
    #[test]
    fn query_each_stops_when_the_function_says_so() {
        let steps = each_steps(join(&[rows(&[1, 2, 3]), row_header(0, 0)]), close_and(OP_COMMIT));
        let (result, seen, affected) = run_each(steps, |n| Ok(if n == 2 { Break(()) } else { Continue(()) }));
        assert_eq!((result.unwrap(), seen, affected), (end(2, false), vec![1, 2], Some(2)));
    }

    #[test]
    fn an_error_from_the_function_closes_the_cursor_and_rolls_back() {
        let steps = each_steps(join(&[rows(&[1, 2]), row_header(0, 0)]), close_and(OP_ROLLBACK));
        let (result, seen, _) = run_each(steps, |_| Err(user_error()));
        assert!(matches!(result, Err(Error::PoolError(ref m)) if m == "da funcao"), "{result:?}");
        assert_eq!(seen, [1]);
    }

    /// `panic` na funcao: a mesma limpeza, e a conexao continua boa.
    #[test]
    fn a_panic_in_the_function_closes_the_cursor_and_rolls_back() {
        let steps = each_steps(join(&[rows(&[1]), row_header(0, 0)]), close_and(OP_ROLLBACK));
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut stmt = conn.prepare(SELECT).unwrap();
            let _ = stmt.query_each((), |_| panic!("de proposito"));
        }));
        assert!(caught.is_err());
        assert_eq!(conn.test_default_handle(), -1);
        assert!(!conn.is_broken());
        drop(conn);
        server.verify();
    }

    /// As linhas que chegaram antes do erro sao entregues. Quem para antes da linha com erro nao o ve, seja qual
    /// for o tamanho do lote em que ele veio.
    #[test]
    fn rows_received_before_a_fetch_error_are_delivered_and_then_the_error_is_returned() {
        for stop_at in [99, 1, 2] {
            let stops = stop_at != 99;
            let answer = join(&[rows(&[1, 2]), response(0, &gds_error())]);
            let steps = each_steps(answer, close_and(if stops { OP_COMMIT } else { OP_ROLLBACK }));
            let (result, seen, _) = run_each(steps, |n| Ok(if n == stop_at { Break(()) } else { Continue(()) }));
            if stops {
                assert_eq!(result.unwrap(), end(stop_at as usize, false));
            } else {
                assert!(matches!(result, Err(Error::FirebirdError(ref e)) if e.message.contains("arithmetic")), "{result:?}");
            }
            assert_eq!(seen, if stop_at == 1 { vec![1] } else { vec![1, 2] });
        }
    }

    /// Conexao que cai depois das linhas do lote: parar antes nao esconde a queda, nem numa transacao de quem chamou.
    #[test]
    fn a_connection_lost_inside_the_batch_is_reported_even_when_the_function_stops() {
        let describe = describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_LONG, 4);
        let prepared = join(&[response(TRANS as u32, &[]), response(STMT, &[]), response_buf(0, &describe, &[])]);
        let mut conn = connection(join(&[prepared, response(0, &[]), rows(&[1, 2])]));
        {
            let mut trans = conn.transaction().unwrap();
            let result = trans.prepare(SELECT).unwrap().query_each((), |_| Ok(Break(())));
            assert!(matches!(result, Err(Error::IoError(_))), "{result:?}");
        }
        assert!(conn.is_broken());
    }

    #[test]
    fn a_refused_commit_at_the_end_of_query_each_is_returned_and_rolled_back() {
        let refused = vec![
            Step::Expect(join(&[free_request(1), end_request(OP_COMMIT)])),
            Step::Send(join(&[response(0, &[]), response(0, &gds_error())])),
            Step::Expect(end_request(OP_ROLLBACK)),
            Step::Send(ok(1)),
        ];
        let (result, seen, _) = run_each(each_steps(join(&[rows(&[1]), row_header(100, 0)]), refused), |_| Ok(Continue(())));
        assert!(matches!(result, Err(Error::FirebirdError(_))), "{result:?}");
        assert_eq!(seen, [1]);
    }

    /// Transacao explicita, snapshot mantido, trabalho pendente e statement sem autocommit: so o
    /// cursor e fechado, com sucesso ou com erro da funcao.
    #[test]
    fn query_each_never_ends_a_transaction_that_is_not_its_own() {
        let blr = one_column_blr(SQL_TYPE_LONG, 4);
        for case in ["explicita", "snapshot", "pendente", "sem autocommit"] {
            for fails in [false, true] {
                let mut steps = Vec::from(prepare_steps(&describe_one_column(ISC_INFO_SQL_STMT_SELECT, SQL_TYPE_LONG, 4)));
                steps.extend([
                    Step::Expect(join(&[execute_request(TRANS), fetch_request(&blr)])),
                    Step::Send(join(&[response(0, &[]), rows(&[1]), row_header(100, 0)])),
                    Step::Expect(join(&[free_request(1), free_request(2)])),
                ]);
                let server = FakeServer::new(steps);
                let mut conn = server.connection();
                let trans = (case == "explicita").then_some(TRANS);
                let autocommit = !matches!(case, "explicita" | "sem autocommit");
                if trans.is_none() {
                    conn.test_set_default(TRANS);
                    conn.held.set(case == "snapshot");
                    conn.dirty.set(case == "pendente");
                }
                let result = conn
                    ._prepare(SELECT, trans, autocommit)
                    .unwrap()
                    .query_each((), |_| if fails { Err(user_error()) } else { Ok(Continue(())) });
                assert_eq!(result.is_err(), fails, "{case}");
                if case == "sem autocommit" {
                    assert!(conn.dirty.get(), "o trabalho pendente nao foi anotado");
                }
                assert_eq!(conn.test_default_handle(), if case == "explicita" { -1 } else { TRANS }, "{case}");
                conn.test_set_default(-1);
                drop(conn);
                server.verify();
            }
        }
    }

    /// Linha unica: zero ou uma chamada, depois de a resposta inteira ter sido lida. Comando sem
    /// saida: nenhuma, e a contagem e a do servidor.
    #[test]
    fn query_each_on_statements_without_a_cursor() {
        for (count, delivered) in [(1u32, vec![7]), (0, vec![])] {
            let describe = describe_one_column(ISC_INFO_SQL_STMT_EXEC_PROCEDURE, SQL_TYPE_LONG, 4);
            let head = [OP_EXECUTE2, STMT, TRANS as u32, 0, 0, 0].map(u32b).concat();
            let blr = xdr(&one_column_blr(SQL_TYPE_LONG, 4));
            let row = if count == 1 { join(&[vec![0; 4], u32b(7)]) } else { vec![] };
            let mut steps = Vec::from(prepare_steps(&describe));
            steps.extend([
                Step::Expect(join(&[head, blr, u32b(0), u32b(0)])),
                Step::Send(join(&[u32b(OP_SQL_RESPONSE), u32b(count), row, response(0, &[])])),
                Step::Expect(free_request(2)),
            ]);
            let server = FakeServer::new(steps);
            let mut conn = server.connection();
            {
                let mut stmt = conn._prepare(SELECT, Some(TRANS), false).unwrap();
                let mut seen: Vec<i32> = Vec::new();
                let result = stmt.query_each((), |row| {
                    seen.push(row.get(0)?);
                    Ok(Continue(()))
                });
                assert_eq!(result.unwrap(), end(delivered.len(), true));
                assert_eq!(seen, delivered);
            }
            drop(conn);
            server.verify();
        }

        let mut steps = Vec::from(prepare_steps(&describe_of(ISC_INFO_SQL_STMT_UPDATE)));
        let counts = [ISC_INFO_SQL_RECORDS, 8, 0, 15, 4, 0, 3, 0, 0, 0, ISC_INFO_END, ISC_INFO_END];
        steps.extend([Step::Skip, Step::Send(join(&[response(0, &[]), response_buf(0, &counts, &[])])), Step::Expect(free_request(2))]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn._prepare(SELECT, Some(TRANS), false).unwrap();
            let result = stmt.query_each((), |_| panic!("comando sem saida nao tem linha"));
            assert_eq!(result.unwrap(), end(0, true));
            assert_eq!(stmt.affected_rows(), Some(3));
        }
        drop(conn);
        server.verify();
    }

    /// BLOB que nao veio junto so e lido na hora de entregar a linha dele.
    #[test]
    fn query_each_reads_a_blob_only_when_its_row_is_delivered() {
        let steps = vec![
            Step::Expect(join(&[execute_request_19(), fetch_request(&blobs_blr(1))])),
            Step::Send(join(&[response(0, &[]), blob_row(&[Some(1)]), blob_row(&[Some(2)]), row_header(0, 0)])),
            Step::Expect(open_and_get_request(1)),
            Step::Send(join(&[response(9, &[]), response_buf(2, &segments(&[b"um"]), &[])])),
            Step::Expect(join(&[close_blob_request(9), free_request(1), free_request(2)])),
        ];
        with_blob_statement(steps, ISC_INFO_SQL_STMT_SELECT, &[TEXT], |stmt| {
            let result = stmt.query_each((), |row| {
                assert_eq!(row.get::<String>(0)?, "um");
                Ok(Break(()))
            });
            assert_eq!(result.unwrap(), end(1, false));
        });
    }

    /// Um lote guarda no maximo 16 MB de BLOB em linha; o que passa e lido quando a linha dele e
    /// entregue. Nenhuma linha se perde.
    #[test]
    fn query_each_keeps_a_limited_amount_of_inline_blobs_per_batch() {
        const SIZE: usize = 60_000;
        let fits = 16 * 1024 * 1024 / SIZE;
        let total = fits + 2;
        let content = vec![b'x'; SIZE];
        let mut answer = response(0, &[]);
        for _ in 0..total {
            answer.extend(inline_blob(TRANS, 1, &segments(&[&content])));
            answer.extend(blob_row(&[Some(1)]));
        }
        answer.extend(row_header(100, 0));
        let read = || Step::Send(join(&[response(9, &[]), response_buf(2, &segments(&[b"lido"]), &[])]));
        let steps = vec![
            Step::Expect(join(&[execute_request_19(), fetch_request(&blobs_blr(1))])),
            Step::Send(answer),
            Step::Expect(open_and_get_request(1)),
            read(),
            Step::Expect(join(&[close_blob_request(9), open_and_get_request(1)])),
            Step::Send(response(0, &[])),
            read(),
            Step::Expect(join(&[close_blob_request(9), free_request(1), free_request(2)])),
        ];
        with_blob_statement(steps, ISC_INFO_SQL_STMT_SELECT, &[TEXT], |stmt| {
            let mut lengths = Vec::new();
            let result = stmt.query_each((), |row| {
                lengths.push(row.get::<String>(0)?.len());
                Ok(Continue(()))
            });
            assert_eq!(result.unwrap(), end(total, true));
            assert_eq!(lengths[..fits], vec![SIZE; fits]);
            assert_eq!(lengths[fits..], [4, 4]);
        });
    }

    // ---- BLOB ----

    const TEXT: u32 = 1;
    const BINARY: u32 = 0;

    /// Describe com uma coluna BLOB para cada subtipo.
    fn describe_blobs(stmt_type: u32, subtypes: &[u32]) -> Vec<u8> {
        let mut v = info_item(ISC_INFO_SQL_STMT_TYPE, &stmt_type.to_le_bytes());
        v.push(ISC_INFO_SQL_SELECT);
        v.extend(info_item(ISC_INFO_SQL_DESCRIBE_VARS, &(subtypes.len() as u32).to_le_bytes()));
        for (i, subtype) in subtypes.iter().enumerate() {
            v.extend(info_item(ISC_INFO_SQL_SQLDA_SEQ, &(i as u32 + 1).to_le_bytes()));
            v.extend(info_item(ISC_INFO_SQL_TYPE, &(SQL_TYPE_BLOB + 1).to_le_bytes()));
            v.extend(info_item(ISC_INFO_SQL_SUB_TYPE, &subtype.to_le_bytes()));
            v.extend(info_item(ISC_INFO_SQL_LENGTH, &8u32.to_le_bytes()));
            v.push(ISC_INFO_SQL_DESCRIBE_END);
        }
        v.push(ISC_INFO_END);
        v
    }
    fn blobs_blr(columns: usize) -> Vec<u8> {
        let column = |_| {
            let mut x = XSQLVar::new();
            x.sqltype = SQL_TYPE_BLOB;
            x.sqllen = 8;
            x
        };
        columns_blr(&(0..columns).map(column).collect::<Vec<_>>()).unwrap()
    }
    /// No protocolo 19 o execute diz ate que tamanho o BLOB pode vir junto da linha.
    fn execute_request_19() -> Vec<u8> {
        join(&[execute_request(TRANS), u32b(0), u32b(65535)])
    }
    fn inline_blob(trans: i32, id: u8, data: &[u8]) -> Vec<u8> {
        join(&[u32b(OP_INLINE_BLOB), u32b(trans as u32), vec![id; 8], xdr(b"info."), xdr(data)])
    }
    fn segments(parts: &[&[u8]]) -> Vec<u8> {
        parts.iter().flat_map(|p| [&(p.len() as u16).to_le_bytes()[..], p].concat()).collect()
    }
    /// Mapa de nulos e os ids dos BLOBs da linha.
    fn blob_cells(ids: &[Option<u8>]) -> Vec<u8> {
        let mut v = vec![0u8; 4];
        for (i, id) in ids.iter().enumerate() {
            match id {
                Some(id) => v.extend([*id; 8]),
                None => v[i / 8] |= 1 << (i % 8),
            }
        }
        v
    }
    fn blob_row(ids: &[Option<u8>]) -> Vec<u8> {
        join(&[row_header(0, 1), blob_cells(ids)])
    }
    fn get_request(blob: i32) -> Vec<u8> {
        join(&[u32b(OP_GET_SEGMENT), u32b(blob as u32), u32b(65535), u32b(0)])
    }
    /// Abrir e pedir o 1o pedaco no mesmo envio: o pedaco e "do ultimo objeto criado".
    fn open_and_get_request(id: u8) -> Vec<u8> {
        join(&[u32b(OP_OPEN_BLOB2), u32b(0), u32b(TRANS as u32), vec![id; 8], get_request(-1)])
    }
    fn close_blob_request(blob: u32) -> Vec<u8> {
        join(&[u32b(OP_CLOSE_BLOB), u32b(blob)])
    }
    fn error_of(gds: u32) -> Vec<u8> {
        join(&[u32b(ISC_ARG_GDS), u32b(gds)])
    }
    /// Conexao no protocolo 19 com um statement preparado na transacao explicita `TRANS`.
    fn with_blob_statement(steps: Vec<Step>, stmt_type: u32, subtypes: &[u32], test: impl FnOnce(&mut Statement<'_>)) {
        let mut all = Vec::from(prepare_steps(&describe_blobs(stmt_type, subtypes)));
        all.extend(steps);
        let server = FakeServer::new(all);
        let mut conn = server.connection();
        conn.wp.borrow_mut().protocol_version = 19;
        test(&mut conn._prepare(SELECT, Some(TRANS), false).unwrap());
        drop(conn);
        server.verify();
    }
    type TextAndBinary = (Option<String>, Option<Vec<u8>>);
    fn text_and_binary(stmt: &mut Statement<'_>) -> Result<Vec<TextAndBinary>, Error> {
        stmt.query_map((), |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }
    fn cells(text: Option<&str>, binary: Option<&[u8]>) -> TextAndBinary {
        (text.map(str::to_owned), binary.map(<[u8]>::to_vec))
    }

    #[test]
    fn blobs_sent_with_the_row_need_no_request_of_their_own() {
        let steps = vec![
            Step::Expect(join(&[execute_request_19(), fetch_request(&blobs_blr(2))])),
            Step::Send(join(&[
                response(0, &[]),
                inline_blob(TRANS, 1, &segments(&[b"abc", b"de"])),
                inline_blob(TRANS, 2, &[]), // vazio nao e nulo
                blob_row(&[Some(1), Some(2)]),
                // SELECT b, b: o servidor manda duas vezes
                inline_blob(TRANS, 3, &segments(&[b"x"])),
                u32b(OP_DUMMY),
                inline_blob(TRANS, 3, &segments(&[b"x"])),
                blob_row(&[Some(3), Some(3)]),
                inline_blob(TRANS, 4, &segments(&[b"", b"fim"])),
                blob_row(&[None, Some(4)]),
                row_header(100, 0),
            ])),
            Step::Expect(join(&[free_request(1), free_request(2)])),
        ];
        with_blob_statement(steps, ISC_INFO_SQL_STMT_SELECT, &[TEXT, BINARY], |stmt| {
            assert_eq!(
                text_and_binary(stmt).unwrap(),
                [
                    cells(Some("abcde"), Some(b"")),
                    cells(Some("x"), Some(b"x")),
                    cells(None, Some(b"fim")),
                ]
            );
        });
    }

    /// O que veio junto vale so para a linha seguinte e so na transacao dela; o resto e lido.
    #[test]
    fn a_blob_that_did_not_come_with_its_row_is_read_from_the_server() {
        let steps = vec![
            Step::Expect(join(&[execute_request_19(), fetch_request(&blobs_blr(2))])),
            Step::Send(join(&[
                response(0, &[]),
                inline_blob(TRANS, 1, &segments(&[b"um"])),
                blob_row(&[Some(1), Some(2)]),
                inline_blob(TRANS + 1, 3, &segments(&[b"de outra transacao"])),
                blob_row(&[Some(3), None]),
                blob_row(&[Some(1), None]),
                row_header(100, 0),
            ])),
            Step::Expect(open_and_get_request(2)),
            Step::Send(join(&[response(9, &[]), response_buf(2, &segments(&[b"dois"]), &[])])),
            Step::Expect(join(&[close_blob_request(9), open_and_get_request(3)])),
            Step::Send(join(&[response(0, &[]), response(8, &[]), response_buf(2, &segments(&[b"tres"]), &[])])),
            Step::Expect(join(&[close_blob_request(8), open_and_get_request(1)])),
            Step::Send(join(&[response(0, &[]), response(7, &[]), response_buf(2, &segments(&[b"outra vez"]), &[])])),
            Step::Expect(join(&[close_blob_request(7), free_request(1), free_request(2)])),
        ];
        with_blob_statement(steps, ISC_INFO_SQL_STMT_SELECT, &[TEXT, BINARY], |stmt| {
            assert_eq!(
                text_and_binary(stmt).unwrap(),
                [cells(Some("um"), Some(b"dois")), cells(Some("tres"), None), cells(Some("outra vez"), None)]
            );
        });
    }

    /// Depois do 1o pedaco, quatro pedidos por envio, com o numero real do BLOB.
    #[test]
    fn a_large_blob_is_read_in_groups_of_four_requests() {
        let steps = vec![
            Step::Expect(join(&[execute_request_19(), fetch_request(&blobs_blr(1))])),
            Step::Send(join(&[response(0, &[]), blob_row(&[Some(1)]), row_header(100, 0)])),
            Step::Expect(open_and_get_request(1)),
            Step::Send(join(&[response(9, &[]), response_buf(0, &segments(&[b"a", b"b"]), &[])])),
            Step::Expect(join(&vec![get_request(9); 4])),
            Step::Send(join(&[
                response_buf(1, &segments(&[b"c"]), &[]),
                response_buf(0, &segments(&[b"d"]), &[]),
                response_buf(2, &segments(&[b"e"]), &[]),
                response_buf(2, &[], &[]), // pedido depois do fim
            ])),
            Step::Expect(join(&[close_blob_request(9), free_request(1), free_request(2)])),
        ];
        with_blob_statement(steps, ISC_INFO_SQL_STMT_SELECT, &[TEXT], |stmt| {
            let text: Vec<String> = stmt.query_map((), |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
            assert_eq!(text, ["abcde"]);
        });
    }

    /// Erro no meio do grupo: o resto do grupo e lido, o BLOB e fechado e volta o erro.
    #[test]
    fn an_error_in_the_middle_of_a_group_reads_the_rest_and_closes_the_blob() {
        let steps = vec![
            Step::Expect(join(&[execute_request_19(), fetch_request(&blobs_blr(1))])),
            Step::Send(join(&[response(0, &[]), blob_row(&[Some(1)]), row_header(100, 0)])),
            Step::Expect(open_and_get_request(1)),
            Step::Send(join(&[response(9, &[]), response_buf(0, &segments(&[b"a"]), &[])])),
            Step::Expect(join(&vec![get_request(9); 4])),
            Step::Send(join(&[
                response_buf(0, &segments(&[b"b"]), &[]),
                response(0, &gds_error()),
                response_buf(0, &segments(&[b"c"]), &[]),
                response(0, &error_of(335544344)),
            ])),
            Step::Expect(join(&[close_blob_request(9), free_request(1), free_request(2)])),
        ];
        with_blob_statement(steps, ISC_INFO_SQL_STMT_SELECT, &[TEXT], |stmt| {
            assert!(matches!(stmt.query(()), Err(Error::FirebirdError(ref e)) if e.message.contains("arithmetic")));
            assert!(!stmt.test_connection().is_broken());
        });
    }

    /// Sem prazo de socket, o resto de um grupo que falhou ainda tem prazo.
    #[test]
    fn the_rest_of_a_failed_group_has_a_deadline_even_without_a_socket_timeout() {
        let mut steps = Vec::from(prepare_steps(&describe_blobs(ISC_INFO_SQL_STMT_SELECT, &[TEXT])));
        steps.extend([
            Step::Expect(join(&[execute_request(TRANS), fetch_request(&blobs_blr(1))])),
            Step::Send(join(&[response(0, &[]), blob_row(&[Some(1)]), row_header(100, 0)])),
            Step::Expect(open_and_get_request(1)),
            Step::Send(response(0, &gds_error())),
            Step::Pause(Duration::from_millis(1800)),
        ]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection_with("&socket_timeout=0");
        {
            let mut stmt = conn._prepare(SELECT, Some(TRANS), false).unwrap();
            let started = std::time::Instant::now();
            assert!(matches!(stmt.query(()), Err(Error::FirebirdError(ref e)) if e.message.contains("arithmetic")));
            assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
        }
        assert!(conn.is_broken());
        drop(conn);
        server.verify();
    }

    #[test]
    fn a_malformed_inline_blob_is_an_error_and_breaks_the_connection() {
        let packet = |info: Vec<u8>, data: Vec<u8>| join(&[u32b(OP_INLINE_BLOB), u32b(TRANS as u32), vec![1; 8], info, data]);
        let mut dirty_padding = xdr(&segments(&[b"abc"]));
        *dirty_padding.last_mut().unwrap() = 1;
        for (case, bad) in [
            ("segmento maior que os dados", packet(xdr(b""), xdr(&[9, 0, b'a']))),
            ("tamanho de segmento partido", packet(xdr(b""), xdr(&[1, 0, b'a', 1]))),
            ("dados acima do limite", packet(xdr(b""), u32b(65536))),
            ("informacao acima do limite", packet(u32b(65536), vec![])),
            ("enchimento sujo", packet(xdr(b""), dirty_padding)),
        ] {
            let steps = vec![
                Step::Expect(join(&[execute_request_19(), fetch_request(&blobs_blr(1))])),
                Step::Send(join(&[response(0, &[]), bad, blob_row(&[Some(1)]), row_header(100, 0)])),
            ];
            with_blob_statement(steps, ISC_INFO_SQL_STMT_SELECT, &[TEXT], |stmt| {
                assert!(stmt.query(()).is_err(), "{case}");
                assert!(stmt.test_connection().is_broken(), "{case}");
            });
        }
    }

    /// Linha unica (procedure, RETURNING): mesmas regras; o BLOB que veio antes de uma resposta
    /// sem linha nao serve para a execucao seguinte.
    #[test]
    fn a_single_row_answer_follows_the_same_inline_blob_rules() {
        let execute2 = || {
            let head = [OP_EXECUTE2, STMT, TRANS as u32, 0, 0, 0].map(u32b).concat();
            join(&[head, xdr(&blobs_blr(1)), u32b(0), u32b(0), u32b(0), u32b(65535)])
        };
        let sql_row = |id: u8| join(&[u32b(OP_SQL_RESPONSE), u32b(1), blob_cells(&[Some(id)])]);
        let steps = vec![
            Step::Expect(execute2()),
            Step::Send(join(&[
                inline_blob(TRANS, 1, &segments(&[b"velho"])),
                u32b(OP_SQL_RESPONSE),
                u32b(0),
                response(0, &gds_error()),
            ])),
            Step::Expect(execute2()),
            Step::Send(join(&[sql_row(1), response(0, &[])])),
            Step::Expect(open_and_get_request(1)),
            Step::Send(join(&[response(9, &[]), response_buf(2, &segments(&[b"novo"]), &[])])),
            Step::Expect(join(&[close_blob_request(9), execute2()])),
            Step::Send(join(&[
                response(0, &[]),
                inline_blob(TRANS, 2, &segments(&[b"junto"])),
                sql_row(2),
                response(0, &[]),
            ])),
            Step::Expect(free_request(2)),
        ];
        with_blob_statement(steps, ISC_INFO_SQL_STMT_EXEC_PROCEDURE, &[TEXT], |stmt| {
            assert!(stmt.query(()).is_err());
            for expected in ["novo", "junto"] {
                let text: String = stmt.query(()).unwrap().next().unwrap().get(0).unwrap();
                assert_eq!(text, expected);
            }
        });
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
            // O pedaco foi pedido junto: a resposta dele e lida e nao vale nada.
            Step::Expect(open_and_get_request(9)),
            Step::Send(join(&[response(0, &gds_error()), response(0, &error_of(335544344))])),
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
        // execute(): o prepare falha (erro SQL); statement solto; rollback; sentinela
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response(0, &gds_error()));
        bytes.extend(response(0, &[])); // free_statement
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
        bytes.extend(response(0, &[])); // free_statement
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

    /// Rollback automatico recusado: ninguem mais encerraria a transacao, e o proximo comando podia
    /// confirmar o que ela gravou ou esperar por uma trava dela. A conexao acaba. Transacao que o
    /// servidor ja nao conhece (um COMMIT mandado como texto) nao e problema.
    #[test]
    fn a_refused_automatic_rollback_ends_the_connection() {
        let refused = gds_error();
        let unknown = join(&[u32b(ISC_ARG_GDS), u32b(335544332)]);
        for (answer, broken) in [(&refused, true), (&unknown, false)] {
            let bytes = join(&[response(11, &[]), response(0, answer), response(9, &[])]);
            let mut conn = connection(bytes.clone());
            drop(conn.transaction().unwrap());
            assert_eq!(conn.is_broken(), broken, "transacao explicita");

            let conn = connection(bytes);
            conn.default_trans().unwrap();
            conn.release_default_if_clean();
            assert_eq!(conn.is_broken(), broken, "transacao padrao");
            assert!(broken || conn.test_default_handle() == -1);
        }
    }

    /// Commit recusado no `execute_batch`: o que ele gravou nao pode ir no commit do proximo.
    #[test]
    fn a_refused_commit_after_execute_batch_is_rolled_back() {
        let steps = vec![
            Step::Expect(begin_request()),
            Step::Send(response(TRANS as u32, &[])),
            Step::Skip,
            Step::Send(response(0, &[])),
            Step::Expect(join(&[u32b(OP_COMMIT), u32b(TRANS as u32)])),
            Step::Send(response(0, &gds_error())),
            Step::Expect(join(&[u32b(OP_ROLLBACK), u32b(TRANS as u32)])),
            Step::Send(response(0, &[])),
        ];
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        assert!(conn.execute_batch("INSERT INTO T VALUES (1)").is_err());
        assert_eq!(conn.test_default_handle(), -1);
        drop(conn);
        server.verify();
    }

    /// SQL recusado no prepare: o statement que o servidor ja tinha alocado e solto.
    #[test]
    fn a_failed_prepare_frees_the_statement() {
        let steps = vec![
            Step::Expect(begin_request()),
            Step::Send(response(TRANS as u32, &[])),
            Step::Skip,
            Step::Send(join(&[response(STMT, &[]), response(0, &gds_error())])),
            Step::Expect(join(&[
                u32b(OP_FREE_STATEMENT), u32b(STMT), u32b(2), u32b(OP_ROLLBACK), u32b(TRANS as u32),
            ])),
            Step::Send(join(&[response(0, &[]), response(0, &[])])),
        ];
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        assert!(conn.prepare("BAD SQL").is_err());
        assert_eq!(conn.test_default_handle(), -1);
        drop(conn);
        server.verify();
    }

    /// Execucao que falha nao deixa a contagem da anterior.
    #[test]
    fn a_failed_execution_forgets_the_previous_row_count() {
        let mut bytes = response(11, &[]);
        bytes.extend(response(5, &[]));
        bytes.extend(response_buf(0, &describe_of(ISC_INFO_SQL_STMT_UPDATE), &[]));
        let too_long = "x".repeat(70_000);
        for each in [false, true] {
            let mut conn = connection(bytes.clone());
            let mut stmt = conn.prepare("UPDATE T SET A=?").unwrap();
            assert_eq!(stmt.affected_rows(), Some(0));
            let failed = if each {
                stmt.query_each((&too_long[..],), |_| unreachable!()).is_err()
            } else {
                stmt.query((&too_long[..],)).is_err()
            };
            assert!(failed);
            assert_eq!(stmt.affected_rows(), None, "query_each={each}");
        }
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
