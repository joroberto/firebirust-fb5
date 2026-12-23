use super::*;
use std::fmt;
use std::ops::Range;

/// Em que ponto um `execute_many` falhou.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchPhase {
    /// Conferindo o comando e as linhas: nada foi enviado.
    Prepare,
    /// Abrindo o lote no servidor.
    Open,
    /// Mandando as linhas.
    Send,
    /// Executando.
    Execute,
    /// Confirmando a transacao, com todas as linhas ja executadas.
    Finish,
}

/// O que aconteceu com a transacao de um `execute_many` que falhou.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchTransaction {
    /// Nenhuma linha ficou gravada: pode repetir.
    RolledBack,
    /// A transacao e de quem chamou e continua aberta, com o que as linhas de antes fizeram.
    LeftToCaller,
    /// A conexao se perdeu no meio: nao repita sem conferir no banco.
    Unknown,
}

/// Resultado de um `execute_many`.
#[derive(Debug)]
pub struct BatchSummary {
    /// Linhas da tabela afetadas por cada linha de parametros; `None` = o servidor nao informou.
    pub affected: Vec<Option<usize>>,
    /// Falha ao soltar o lote no servidor, depois de tudo gravado.
    pub cleanup_error: Option<Error>,
}

/// Falha de um `execute_many`.
#[derive(Debug)]
pub struct BatchError {
    pub phase: BatchPhase,
    /// A linha de parametros que falhou (a partir de 0), quando se sabe qual foi. No lote nativo o
    /// servidor nao diz a linha de um valor que nao se converte para o tipo da coluna.
    pub row: Option<usize>,
    pub error: Error,
    /// Falha ao desfazer ou ao soltar o lote, depois de `error`.
    pub cleanup_error: Option<Error>,
    /// Como em [`BatchSummary`], das linhas executadas antes da falha.
    pub affected: Vec<Option<usize>>,
    /// Linhas que podem ou nao ter sido executadas.
    pub unknown: Option<Range<usize>>,
    pub transaction: BatchTransaction,
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(row) = self.row {
            write!(f, "linha {row} do lote: ")?;
        }
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for BatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Para usar `?` numa funcao que devolve [`Error`]: fica so o erro original.
impl From<BatchError> for Error {
    fn from(e: BatchError) -> Error {
        e.error
    }
}

/// Maior texto (ou BLOB pequeno) que cabe num campo da mensagem.
const MAX_TEXT: usize = 32_765;
/// Cada envio leva no maximo isto, medido no formato do servidor (ele o decodifica de uma vez).
const MAX_PACKET: usize = 1024 * 1024;
/// Cada execucao leva isto: ate 128 KB o servidor guarda as linhas em memoria; o que passa vai para a
/// area temporaria dele e a gravacao fica uns 40% mais lenta.
const GROUP: usize = 128 * 1024;
/// Mas nunca menos linhas que isto: com linhas compridas, a ida e volta de cada execucao custaria mais.
const MIN_GROUP_ROWS: usize = 2000;
/// Nem mais que isto: o servidor recusa mais de 16 MB por execucao.
const MAX_GROUP: usize = 12 * 1024 * 1024;

const BLR_TEXT: u8 = 14;
const BLR_VARYING: u8 = 37;
const BLR_SHORT: u8 = 7;
const BLR_LONG: u8 = 8;
const BLR_INT64: u8 = 16;

/// Todas as linhas ja convertidas, num bloco so de memoria.
#[derive(Default)]
pub(crate) struct ParamRows {
    rows: usize,
    columns: usize,
    cells: Vec<Cell>,
    /// Valor e BLR de cada celula, um atras do outro.
    bytes: Vec<u8>,
}

struct Cell {
    start: usize,
    value: u32,
    blr: u32,
    null: bool,
}

/// O tipo de uma coluna do lote.
#[derive(Clone, Copy, PartialEq)]
enum Column {
    /// So nulos ate aqui.
    Null,
    /// Tamanho do maior texto.
    Text(usize),
    Fixed(u8),
}

/// O formato das mensagens de um lote.
pub(crate) struct Format {
    columns: Vec<Column>,
    pub(crate) blr: Vec<u8>,
    /// Tamanho da mensagem no servidor. Tem de bater com o que ele calcula do BLR.
    pub(crate) length: usize,
    /// Idem, com o alinhamento entre uma mensagem e a seguinte.
    pub(crate) aligned: usize,
}

/// Tipo de tamanho fixo: (tem escala no BLR, bytes no fio, bytes no servidor, alinhamento la).
fn fixed(blr: u8) -> Option<(bool, usize, usize, usize)> {
    Some(match blr {
        BLR_SHORT => (true, 4, 2, 2),
        BLR_LONG => (true, 4, 4, 4),
        BLR_INT64 => (true, 8, 8, 8),
        26 => (true, 16, 16, 8), // INT128
        10 => (false, 4, 4, 4),  // FLOAT
        27 => (false, 8, 8, 8),  // DOUBLE
        12 | 13 => (false, 4, 4, 4), // DATE, TIME
        35 => (false, 8, 8, 4),  // TIMESTAMP
        23 => (false, 4, 1, 1),  // BOOLEAN
        _ => return None,
    })
}

impl Column {
    /// O tipo que serve para as duas; `None` = nenhum.
    fn merge(self, other: Column) -> Option<Column> {
        let integer = |t: u8| matches!(t, BLR_SHORT | BLR_LONG | BLR_INT64);
        match (self, other) {
            (Column::Null, c) | (c, Column::Null) => Some(c),
            (Column::Text(a), Column::Text(b)) => Some(Column::Text(a.max(b))),
            (Column::Fixed(a), Column::Fixed(b)) if a == b => Some(self),
            // Os codigos dos inteiros crescem com o tamanho.
            (Column::Fixed(a), Column::Fixed(b)) if integer(a) && integer(b) => Some(Column::Fixed(a.max(b))),
            _ => None,
        }
    }
}

impl ParamRows {
    /// Converte todas as linhas; no erro, diz qual delas foi recusada.
    pub(crate) fn collect<I>(rows: I) -> Result<ParamRows, (usize, Error)>
    where
        I: IntoIterator,
        I::Item: Params,
    {
        let mut converted = ParamRows::default();
        for (i, row) in rows.into_iter().enumerate() {
            row.__bind().and_then(|params| converted.push(params)).map_err(|e| (i, e))?;
        }
        Ok(converted)
    }

    pub(crate) fn len(&self) -> usize {
        self.rows
    }

    pub(crate) fn push(&mut self, params: Vec<BoundParam>) -> Result<(), Error> {
        if self.rows == 0 {
            self.columns = params.len();
        } else if params.len() != self.columns {
            return Err(Error::ParamError(error::ParamError::new(&format!(
                "a linha tem {} parametros e a primeira tem {}",
                params.len(),
                self.columns
            ))));
        }
        for (value, blr, null) in params {
            let start = self.bytes.len();
            self.bytes.extend_from_slice(&value);
            self.bytes.extend_from_slice(&blr);
            self.cells.push(Cell { start, value: value.len() as u32, blr: blr.len() as u32, null });
        }
        self.rows += 1;
        Ok(())
    }

    fn row(&self, row: usize) -> &[Cell] {
        &self.cells[row * self.columns..][..self.columns]
    }

    /// O valor e o BLR de uma celula.
    fn parts(&self, cell: &Cell) -> (&[u8], &[u8]) {
        self.bytes[cell.start..][..cell.value as usize + cell.blr as usize].split_at(cell.value as usize)
    }

    /// A linha como o `op_execute` a recebe.
    pub(crate) fn params(&self, row: usize) -> Vec<BoundParam> {
        let param = |cell: &Cell| {
            let (value, blr) = self.parts(cell);
            (value.to_vec(), blr.to_vec(), cell.null)
        };
        self.row(row).iter().map(param).collect()
    }

    /// O tipo de um valor; `None` = nao vai pelo lote nativo.
    fn column_of(&self, cell: &Cell) -> Option<Column> {
        if cell.null {
            return Some(Column::Null);
        }
        let (value, blr) = self.parts(cell);
        match *blr {
            [BLR_TEXT, low, high] => {
                let length = u16::from_le_bytes([low, high]) as usize;
                (length <= MAX_TEXT && value.len() == length.next_multiple_of(4)).then_some(Column::Text(length))
            }
            [code] | [code, 0] => {
                let (scaled, wire, ..) = fixed(code)?;
                (scaled == (blr.len() == 2) && value.len() == wire).then_some(Column::Fixed(code))
            }
            _ => None,
        }
    }

    /// Um formato que sirva para todas as linhas; `None` = tem de ir linha a linha.
    pub(crate) fn format(&self) -> Option<Format> {
        if self.columns == 0 || self.columns > i16::MAX as usize {
            return None;
        }
        let mut columns = vec![Column::Null; self.columns];
        for (i, cell) in self.cells.iter().enumerate() {
            let column = &mut columns[i % self.columns];
            *column = column.merge(self.column_of(cell)?)?;
        }

        let mut blr = vec![5, 2, 4, 0];
        blr.extend((columns.len() as u16 * 2).to_le_bytes());
        let mut length = 0usize;
        for column in &columns {
            let (size, alignment) = match *column {
                Column::Null => {
                    blr.extend([BLR_TEXT, 0, 0]);
                    (0, 1)
                }
                Column::Text(longest) => {
                    let declared = longest.max(1);
                    blr.push(BLR_VARYING);
                    blr.extend((declared as u16).to_le_bytes());
                    (declared + 2, 2)
                }
                Column::Fixed(code) => {
                    let (scaled, _, size, alignment) = fixed(code)?;
                    blr.push(code);
                    if scaled {
                        blr.push(0);
                    }
                    (size, alignment)
                }
            };
            blr.extend([BLR_SHORT, 0]); // indicador de nulo: 2 bytes, em endereco par
            length = (length.next_multiple_of(alignment) + size).next_multiple_of(2) + 2;
        }
        blr.extend([255, 76]);
        let aligned = length.next_multiple_of(8);
        (aligned <= MAX_PACKET).then_some(Format { columns, blr, length, aligned })
    }

    /// Acrescenta a `out` a linha no formato do lote: mapa de nulos e os valores nao nulos.
    pub(crate) fn append_message(&self, row: usize, format: &Format, out: &mut Vec<u8>) {
        let nulls = out.len();
        out.resize(nulls + self.columns.div_ceil(8).next_multiple_of(4), 0);
        for (i, (cell, column)) in self.row(row).iter().zip(&format.columns).enumerate() {
            if cell.null {
                out[nulls + i / 8] |= 1 << (i % 8);
                continue;
            }
            let (value, blr) = self.parts(cell);
            match column {
                Column::Text(_) => {
                    out.extend([0, 0, blr[2], blr[1]]); // tamanho, em 4 bytes
                    out.extend_from_slice(value);
                }
                // Inteiro menor numa coluna de 64 bits: repete o sinal na frente.
                Column::Fixed(BLR_INT64) if value.len() == 4 => {
                    out.extend([if value[0] >= 0x80 { 0xff } else { 0 }; 4]);
                    out.extend_from_slice(value);
                }
                _ => out.extend_from_slice(value),
            }
        }
    }
}

/// Como encerrar a transacao depois de um lote.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchEnd {
    Commit,
    Rollback,
    /// E de quem chamou.
    Keep,
}

/// Andamento de um `execute_many`, para o erro contar ate onde ele foi.
struct Progress {
    phase: BatchPhase,
    row: Option<usize>,
    affected: Vec<Option<usize>>,
    unknown: Option<Range<usize>>,
    /// O servidor aceitou o lote: falta solta-lo.
    open: bool,
}

impl Statement<'_> {
    /// Executa um INSERT, UPDATE, DELETE ou EXECUTE PROCEDURE sem saida uma vez para cada linha de
    /// parametros. A partir do Firebird 4 as linhas vao juntas, sem uma ida e volta por linha.
    ///
    /// Com autocommit e tudo ou nada: uma confirmacao no fim, ou tudo desfeito. Se a transacao da
    /// conexao tem trabalho de outros comandos por confirmar, a chamada e recusada. Em transacao
    /// explicita ou `prepare_no_autocommit`, quem chamou confirma ou desfaz.
    ///
    /// Para na primeira linha com erro; [`BatchError`] diz qual foi e o que aconteceu com a
    /// transacao. As linhas sao todas convertidas em memoria antes de a primeira ser enviada: para
    /// milhoes delas, chame em partes dentro de uma transacao.
    ///
    /// ```no_run
    /// # use firebirust::{Connection, Error};
    /// # fn exemplo(conn: &mut Connection) -> Result<(), Error> {
    /// let rows = [(1, "um"), (2, "dois")];
    /// conn.prepare("INSERT INTO T (ID, NOME) VALUES (?, ?)")?.execute_many(rows)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn execute_many<I>(&mut self, rows: I) -> Result<BatchSummary, BatchError>
    where
        I: IntoIterator,
        I::Item: Params,
    {
        self.state.execute_many(self.conn, ParamRows::collect(rows))
    }
}

impl StatementState {
    pub(crate) fn execute_many(
        &mut self,
        conn: &Connection,
        rows: Result<ParamRows, (usize, Error)>,
    ) -> Result<BatchSummary, BatchError> {
        self.last_affected = None;
        let autocommit = should_autocommit(self.autocommit, self.explicit_trans);
        let own = autocommit && !conn.has_pending_work();
        let undone = if own { BatchTransaction::RolledBack } else { BatchTransaction::LeftToCaller };
        // Recusa antes de enviar: a transacao que o prepare abriu nao fica aberta.
        let _undo = autocommit.then(|| UndoOnDrop(conn));

        let refuse = |row, error| BatchError {
            phase: BatchPhase::Prepare,
            row,
            error,
            cleanup_error: None,
            affected: Vec::new(),
            unknown: None,
            transaction: undone,
        };
        self.check_batch(autocommit && !own).map_err(|e| refuse(None, e))?;
        let converted = rows.map_err(|(row, e)| refuse(Some(row), e))?;
        if converted.len() == 0 {
            self.last_affected = Some(0);
            return Ok(BatchSummary { affected: Vec::new(), cleanup_error: None });
        }

        if self.explicit_trans.is_none() && !self.autocommit {
            conn.mark_dirty();
        }
        let mut progress = Progress {
            phase: BatchPhase::Open,
            row: None,
            affected: Vec::with_capacity(converted.len()),
            unknown: None,
            open: false,
        };
        let mut sent = self.trans(conn).and_then(|trans| self.send_batch(conn, &converted, trans, &mut progress));
        if own && sent.is_ok() {
            sent = conn.check_interrupt();
        }
        let how = match (own, &sent) {
            (false, _) => BatchEnd::Keep,
            (true, Ok(())) => BatchEnd::Commit,
            (true, Err(_)) => BatchEnd::Rollback,
        };
        let (mut cleanup_error, ended) = conn.end_batch(progress.open.then_some(self.stmt_handle), how);
        let error = match (sent, ended) {
            (Err(e), ended) => {
                cleanup_error = cleanup_error.or(ended.err());
                e
            }
            (Ok(()), Err(e)) if own || conn.is_broken() => {
                progress.phase = BatchPhase::Finish;
                if own {
                    cleanup_error = cleanup_error.or(conn.end_batch(None, BatchEnd::Rollback).1.err());
                }
                e
            }
            (Ok(()), ended) => {
                self.last_affected = progress.affected.iter().copied().sum();
                return Ok(BatchSummary {
                    affected: progress.affected,
                    cleanup_error: cleanup_error.or(ended.err()),
                });
            }
        };
        Err(BatchError {
            phase: progress.phase,
            row: progress.row,
            error,
            cleanup_error,
            affected: progress.affected,
            unknown: progress.unknown,
            transaction: if conn.is_broken() { BatchTransaction::Unknown } else { undone },
        })
    }

    fn check_batch(&self, over_pending_work: bool) -> Result<(), Error> {
        let refuse = |message: &str| Err(Error::ParamError(error::ParamError::new(message)));
        let accepted = matches!(
            self.stmt_type,
            ISC_INFO_SQL_STMT_INSERT
                | ISC_INFO_SQL_STMT_UPDATE
                | ISC_INFO_SQL_STMT_DELETE
                | ISC_INFO_SQL_STMT_EXEC_PROCEDURE
        );
        if !accepted || !self.xsqlda.is_empty() {
            return refuse("execute_many aceita INSERT, UPDATE, DELETE e EXECUTE PROCEDURE sem colunas de saida");
        }
        if over_pending_work {
            return refuse("a transacao da conexao tem trabalho por confirmar: confirme ou desfaca antes do execute_many");
        }
        Ok(())
    }

    /// Manda e executa as linhas, sem encerrar nada: pelo lote nativo ou, se nao der, uma a uma.
    fn send_batch(&self, conn: &Connection, rows: &ParamRows, trans: i32, progress: &mut Progress) -> Result<(), Error> {
        let native = rows.len() > 1
            && conn.has_native_batch()
            && self.stmt_type != ISC_INFO_SQL_STMT_EXEC_PROCEDURE;
        if let Some(format) = native.then(|| rows.format()).flatten() {
            conn._open_batch(self.stmt_handle, &format.blr, format.length, &mut progress.open)?;
            if progress.open {
                return self.send_native_batch(conn, rows, &format, trans, progress);
            }
            // Recusado sem que nenhuma linha saisse. Se o servidor falhou depois de criar o lote,
            // isto o solta; sem lote, e um erro que a limpeza ignora.
            conn._free_statement(self.stmt_handle, DSQL_CLOSE);
        }

        progress.phase = BatchPhase::Execute;
        for row in 0..rows.len() {
            conn.check_interrupt()?;
            match conn._execute_statement(trans, self.stmt_handle, self.stmt_type, &rows.params(row)) {
                Ok(affected) => progress.affected.push(affected),
                Err(e) => {
                    progress.row = Some(row);
                    if conn.is_broken() {
                        progress.unknown = Some(row..row + 1);
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn send_native_batch(
        &self,
        conn: &Connection,
        rows: &ParamRows,
        format: &Format,
        trans: i32,
        progress: &mut Progress,
    ) -> Result<(), Error> {
        let per_packet = (MAX_PACKET / format.aligned).max(1);
        let per_group = (GROUP / format.aligned).max(MIN_GROUP_ROWS).min(MAX_GROUP / format.aligned);
        for start in (0..rows.len()).step_by(per_group) {
            conn.check_interrupt()?;
            let group = start..rows.len().min(start + per_group);
            progress.phase = BatchPhase::Send;
            let mut executing = false;
            let answer = conn._execute_batch_group(
                self.stmt_handle,
                trans,
                group.clone(),
                per_packet,
                &mut executing,
                |row, out| rows.append_message(row, format, out),
            );
            if executing {
                progress.phase = BatchPhase::Execute;
            }
            let state = match answer {
                Ok(state) => state,
                Err(e) => {
                    progress.unknown = executing.then_some(group);
                    return Err(e);
                }
            };
            if let Some(e) = state.message_error {
                // Faltou uma mensagem: as linhas executadas nao correspondem mais as enviadas.
                progress.phase = BatchPhase::Send;
                progress.unknown = (!state.affected.is_empty() || state.failure.is_some()).then_some(group);
                return Err(e);
            }
            progress.affected.extend(state.affected);
            if let Some((row, e)) = state.failure {
                progress.row = Some(start + row);
                return Err(e);
            }
        }
        Ok(())
    }
}
