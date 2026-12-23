use super::batch::{BatchError, BatchPhase, BatchSummary, BatchTransaction, ParamRows};
use crate::fake_server::{FakeServer, Step, join};
use crate::wireprotocol::fluxo_de_fio::{allocate_request, gds_error, prepare_request, response, response_buf, u32b, xdr};
use crate::wireprotocol::{BUFFER_LEN, WireProtocol};
use crate::*;

const STMT: u32 = 5;
const TRANS: i32 = 77;
const SQL: &str = "INSERT INTO T VALUES (?, ?)";

// ---- formato e mensagens ----

fn rows_of(rows: Vec<Vec<Param>>) -> ParamRows {
    let mut converted = ParamRows::default();
    for row in rows {
        converted.push(row.iter().map(ToSqlParam::to_value_blr_isnull).collect()).unwrap();
    }
    converted
}
fn date() -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap()
}

/// Cada tipo com o tamanho e o alinhamento que o servidor calcula do BLR (`align.h`), depois de um
/// campo de 1 byte para o alinhamento aparecer. O lote e recusado se o total nao bater.
#[test]
fn each_type_has_the_size_and_alignment_of_the_server() {
    let time = date().and_hms_opt(10, 20, 30).unwrap();
    // (valor, BLR, comeco do valor depois do booleano + seu indicador = 4 bytes, tamanho)
    let cases: Vec<(Param, Vec<u8>, usize, usize)> = vec![
        (Param::Short(1), vec![7, 0], 4, 2),
        (Param::Long(1), vec![8, 0], 4, 4),
        (Param::Int64(1), vec![16, 0], 8, 8),
        (Param::Int128(1), vec![26, 0], 8, 16),
        (Param::Float(1.0), vec![10], 4, 4),
        (Param::Double(1.0), vec![27], 8, 8),
        (Param::Date(date()), vec![12], 4, 4),
        (Param::Time(time.time()), vec![13], 4, 4),
        (Param::TimeStamp(time), vec![35], 4, 8),
        (Param::Boolean(true), vec![23], 4, 1),
        (Param::Text("abc".into()), vec![37, 3, 0], 4, 5),
        (Param::Text(String::new()), vec![37, 1, 0], 4, 3),
        (Param::Blob(vec![0; 10]), vec![37, 10, 0], 4, 12),
        (Param::Null, vec![14, 0, 0], 4, 0),
    ];
    for (value, blr, start, size) in cases {
        let name = format!("{value:?}");
        let format = rows_of(vec![vec![Param::Boolean(false), value]]).format().unwrap();
        let expected = [&[5, 2, 4, 0, 4, 0, 23, 7, 0][..], &blr, &[7, 0, 255, 76]].concat();
        assert_eq!(format.blr, expected, "{name}");
        // indicador de nulo: 2 bytes, em endereco par
        assert_eq!(format.length, (start + size).next_multiple_of(2) + 2, "{name}");
        assert_eq!(format.aligned, format.length.next_multiple_of(8), "{name}");
    }
}

/// Uma coluna tem um tipo so no lote inteiro: nulo combina com tudo, inteiros vao para o maior,
/// texto para o mais comprido. O resto vai linha a linha.
#[test]
fn a_column_gets_one_type_that_fits_every_row() {
    let text = |n: usize| Param::Text("x".repeat(n));
    let column = |values: Vec<Param>| {
        let format = rows_of(values.into_iter().map(|v| vec![v]).collect()).format()?;
        Some(format.blr[6..format.blr.len() - 4].to_vec())
    };
    let cases = vec![
        (vec![Param::Null, Param::Long(1), Param::Null], Some(vec![8, 0])),
        (vec![Param::Short(1), Param::Long(1)], Some(vec![8, 0])),
        (vec![Param::Int64(1), Param::Short(1), Param::Long(1)], Some(vec![16, 0])),
        (vec![text(2), Param::Null, text(300), text(0)], Some(vec![37, 44, 1])),
        (vec![text(2), Param::Decimal(rust_decimal::Decimal::new(12345, 2))], Some(vec![37, 6, 0])),
        (vec![text(32_765)], Some(vec![37, 0xfd, 0x7f])),
        (vec![Param::Null, Param::Null], Some(vec![14, 0, 0])),
        (vec![text(32_766)], None),
        (vec![Param::Blob(vec![0; 40_000])], None),
        (vec![Param::Long(1), text(1)], None),
        (vec![Param::Long(1), Param::Double(1.0)], None),
        (vec![Param::Int64(1), Param::Int128(1)], None),
        (vec![Param::Float(1.0), Param::Double(1.0)], None),
        (vec![Param::Date(date()), Param::TimeStamp(date().and_hms_opt(0, 0, 0).unwrap())], None),
    ];
    for (values, expected) in cases {
        let name = format!("{values:?}").chars().take(80).collect::<String>();
        assert_eq!(column(values), expected, "{name}");
    }
    assert!(rows_of(vec![vec![], vec![]]).format().is_none(), "sem parametro nao ha mensagem");
}

/// A mensagem: mapa de nulos e so os valores nao nulos; inteiro menor alargado com o sinal, texto
/// com o tamanho na frente. O caminho linha a linha recebe os mesmos parametros de sempre.
#[test]
fn a_message_carries_the_values_in_the_format_of_the_column() {
    let rows = vec![
        vec![Param::Long(-2), Param::Text("abcde".into()), Param::Boolean(true)],
        vec![Param::Int64(3), Param::Null, Param::Null],
        vec![Param::Null, Param::Text(String::new()), Param::Boolean(false)],
    ];
    let converted = rows_of(rows.clone());
    let format = converted.format().unwrap();
    let message = |row| {
        let mut out = vec![0xEE]; // o que ja estava no buffer fica
        converted.append_message(row, &format, &mut out);
        assert_eq!(out.remove(0), 0xEE);
        out
    };
    assert_eq!(message(0), join(&[vec![0; 4], (-2i64).to_be_bytes().to_vec(), xdr(b"abcde"), vec![1, 0, 0, 0]]));
    assert_eq!(message(1), join(&[vec![0b110, 0, 0, 0], 3i64.to_be_bytes().to_vec()]));
    assert_eq!(message(2), join(&[vec![1, 0, 0, 0], u32b(0), vec![0; 4]]));
    for (i, row) in rows.iter().enumerate() {
        let expected: Vec<_> = row.iter().map(ToSqlParam::to_value_blr_isnull).collect();
        assert_eq!(converted.params(i), expected);
    }
}

// ---- conversa com o servidor ----

fn begin() -> Vec<u8> {
    let tpb = WireProtocol::tpb(&TransactionOptions::default());
    join(&[u32b(OP_TRANSACTION), u32b(0), xdr(&tpb)])
}
fn describe(stmt_type: u32) -> Vec<u8> {
    [&[ISC_INFO_SQL_STMT_TYPE, 4, 0][..], &stmt_type.to_le_bytes(), &[ISC_INFO_END]].concat()
}
/// Prepare de `SQL`; com `own`, antes dele o begin da transacao padrao.
fn prepared(own: bool, stmt_type: u32) -> Vec<Step> {
    let mut steps = Vec::new();
    if own {
        steps.extend([Step::Expect(begin()), Step::Send(response(TRANS as u32, &[]))]);
    }
    steps.extend([
        Step::Expect(join(&[allocate_request(), prepare_request(-1, TRANS, SQL)])),
        Step::Send(join(&[response(STMT, &[]), response_buf(0, &describe(stmt_type), &[])])),
    ]);
    steps
}
fn info() -> Vec<u8> {
    join(&[u32b(OP_INFO_DATABASE), u32b(0), u32b(0), xdr(&[ISC_INFO_END]), u32b(BUFFER_LEN)])
}
/// Formato de (INTEGER, VARCHAR de `text` bytes).
fn create(text: u8) -> Vec<u8> {
    let blr = [5, 2, 4, 0, 4, 0, 8, 0, 7, 0, 37, text, 0, 7, 0, 255, 76];
    let length = (4 + 2 + 2 + text as u32).next_multiple_of(2) + 2;
    let parameters = [1, 2, 4, 0, 0, 0, 1, 0, 0, 0]; // versao 1; contagem por linha
    join(&[u32b(OP_BATCH_CREATE), u32b(STMT), xdr(&blr), u32b(length), xdr(&parameters)])
}
fn messages(rows: &[(i32, &str)]) -> Vec<u8> {
    let mut v = join(&[u32b(OP_BATCH_MSG), u32b(STMT), u32b(rows.len() as u32)]);
    for (n, text) in rows {
        v.extend(join(&[vec![0; 4], n.to_be_bytes().to_vec(), xdr(text.as_bytes())]));
    }
    v
}
fn exec() -> Vec<u8> {
    join(&[u32b(OP_BATCH_EXEC), u32b(STMT), u32b(TRANS as u32)])
}
fn release() -> Vec<u8> {
    join(&[u32b(OP_BATCH_RLS), u32b(STMT)])
}
fn end(op: u32) -> Vec<u8> {
    join(&[u32b(op), u32b(TRANS as u32)])
}
fn free(mode: u32) -> Vec<u8> {
    join(&[u32b(OP_FREE_STATEMENT), u32b(STMT), u32b(mode)])
}
fn ok(n: usize) -> Vec<u8> {
    response(0, &[]).repeat(n)
}
fn refused() -> Vec<u8> {
    response(0, &gds_error())
}
/// `op_batch_cs`: contagem por linha, linhas com erro e detalhe, linhas com erro sem detalhe.
fn state(counts: &[i32], detailed: &[u32], bare: &[u32]) -> Vec<u8> {
    let sizes = [OP_BATCH_CS, STMT, counts.len() as u32, counts.len() as u32, detailed.len() as u32, bare.len() as u32];
    let mut v = sizes.map(u32b).concat();
    v.extend(counts.iter().flat_map(|c| c.to_be_bytes()));
    for row in detailed {
        v.extend(join(&[u32b(*row), gds_error(), u32b(ISC_ARG_END)]));
    }
    v.extend(bare.iter().flat_map(|row| u32b(*row)));
    v
}

const ROWS: [(i32, &str); 3] = [(1, "a"), (2, "bcd"), (3, "")];

/// De quem e a transacao.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Owner {
    Statement,
    Explicit,
    NoAutocommit,
}

type Outcome = Result<BatchSummary, BatchError>;

fn run_as(owner: Owner, stmt_type: u32, steps: Vec<Step>, rows: &[(i32, &str)], protocol: i32) -> (Outcome, Option<usize>, bool) {
    let mut all = prepared(owner == Owner::Statement, stmt_type);
    all.extend(steps);
    let server = FakeServer::new(all);
    let mut conn = server.connection();
    conn.test_set_protocol(protocol);
    if owner == Owner::NoAutocommit {
        conn.test_set_default(TRANS);
    }
    let explicit = (owner == Owner::Explicit).then_some(TRANS);
    let (outcome, affected) = {
        let mut stmt = conn._prepare(SQL, explicit, owner == Owner::Statement).unwrap();
        let outcome = stmt.execute_many(rows.iter().copied());
        (outcome, stmt.affected_rows())
    };
    let broken = conn.is_broken();
    if !broken {
        let expected = if owner == Owner::NoAutocommit { TRANS } else { -1 };
        assert_eq!(conn.test_default_handle(), expected, "transacao padrao");
        assert_eq!(conn.has_pending_work(), owner == Owner::NoAutocommit);
        conn.test_set_default(-1);
    }
    drop(conn);
    server.verify();
    (outcome, affected, broken)
}
/// INSERT com autocommit no Firebird 5.
fn run(steps: Vec<Step>, rows: &[(i32, &str)]) -> (Outcome, Option<usize>, bool) {
    run_as(Owner::Statement, ISC_INFO_SQL_STMT_INSERT, steps, rows, 17)
}
/// Lote aberto com `ROWS` e a execucao pedida; falta a resposta.
fn sent() -> Vec<Step> {
    vec![
        Step::Expect(join(&[create(3), info()])),
        Step::Send(ok(2)),
        Step::Expect(join(&[messages(&ROWS), exec()])),
    ]
}
fn finish(op: u32) -> Vec<Step> {
    vec![Step::Expect(join(&[release(), end(op)])), Step::Send(ok(2)), Step::Expect(free(2))]
}
fn chain(parts: Vec<Vec<Step>>) -> Vec<Step> {
    parts.into_iter().flatten().collect()
}

#[test]
fn many_rows_go_in_one_message_and_one_execution_and_are_committed_together() {
    let steps = chain(vec![sent(), vec![Step::Send(join(&[ok(1), state(&[1, 1, 1], &[], &[])]))], finish(OP_COMMIT)]);
    let (outcome, affected, _) = run(steps, &ROWS);
    let summary = outcome.unwrap();
    assert_eq!(summary.affected, [Some(1); 3]);
    assert!(summary.cleanup_error.is_none());
    assert_eq!(affected, Some(3));
}

/// O servidor pode nao saber quantas linhas uma delas afetou: a soma tambem fica desconhecida.
#[test]
fn an_unknown_count_makes_the_total_unknown() {
    let steps = chain(vec![sent(), vec![Step::Send(join(&[ok(1), state(&[1, -2, 5], &[], &[])]))], finish(OP_COMMIT)]);
    let (outcome, affected, _) = run_as(Owner::Statement, ISC_INFO_SQL_STMT_UPDATE, steps, &ROWS, 17);
    assert_eq!(outcome.unwrap().affected, [Some(1), None, Some(5)]);
    assert_eq!(affected, None);
}

/// Na transacao de quem chamou nada e confirmado nem desfeito, com sucesso ou com erro.
#[test]
fn the_transaction_of_the_caller_is_never_ended() {
    let closing = || vec![Step::Expect(join(&[release(), info()])), Step::Send(ok(2)), Step::Expect(free(2))];
    for owner in [Owner::Explicit, Owner::NoAutocommit] {
        let good = chain(vec![sent(), vec![Step::Send(join(&[ok(1), state(&[1, 1, 1], &[], &[])]))], closing()]);
        let (outcome, affected, _) = run_as(owner, ISC_INFO_SQL_STMT_INSERT, good, &ROWS, 17);
        assert_eq!((outcome.unwrap().affected.len(), affected), (3, Some(3)), "{owner:?}");

        let bad = chain(vec![sent(), vec![Step::Send(join(&[ok(1), state(&[1, -1], &[1], &[])]))], closing()]);
        let (outcome, affected, _) = run_as(owner, ISC_INFO_SQL_STMT_INSERT, bad, &ROWS, 17);
        let e = outcome.unwrap_err();
        assert_eq!((e.phase, e.row, e.transaction), (BatchPhase::Execute, Some(1), BatchTransaction::LeftToCaller));
        assert_eq!(e.affected, [Some(1)], "{owner:?}");
        assert_eq!(affected, None);
    }
}

/// O servidor para na linha com erro: ela e apontada, as de antes sao conhecidas, tudo e desfeito.
#[test]
fn a_refused_row_is_pointed_out_and_everything_is_rolled_back() {
    for (answer, detail) in [(state(&[1, -1], &[1], &[]), "arithmetic"), (state(&[1, -1], &[], &[1]), "sem detalhe")] {
        let steps = chain(vec![sent(), vec![Step::Send(join(&[ok(1), answer]))], finish(OP_ROLLBACK)]);
        let (outcome, affected, broken) = run(steps, &ROWS);
        let e = outcome.unwrap_err();
        assert_eq!((e.phase, e.row, e.transaction), (BatchPhase::Execute, Some(1), BatchTransaction::RolledBack));
        assert_eq!((&e.affected[..], &e.unknown), (&[Some(1)][..], &None));
        assert!(e.to_string().contains(detail), "{e}");
        assert!(!broken && affected.is_none());
    }
}

/// Erro da execucao inteira: nao se sabe o que foi feito com aquelas linhas.
#[test]
fn a_failed_execution_leaves_its_rows_undetermined() {
    let steps = chain(vec![sent(), vec![Step::Send(join(&[ok(1), refused()]))], finish(OP_ROLLBACK)]);
    let e = run(steps, &ROWS).0.unwrap_err();
    assert_eq!((e.phase, e.row, e.unknown.clone()), (BatchPhase::Execute, None, Some(0..3)));
    assert_eq!(e.transaction, BatchTransaction::RolledBack);
}

/// O servidor nao guardou uma mensagem mas executou o resto: o erro dela sempre aparece.
#[test]
fn a_refused_message_is_reported_even_when_the_execution_answers() {
    for (counts, unknown) in [(&[][..], None), (&[1], Some(0..3))] {
        let steps = chain(vec![sent(), vec![Step::Send(join(&[refused(), state(counts, &[], &[])]))], finish(OP_ROLLBACK)]);
        let e = run(steps, &ROWS).0.unwrap_err();
        assert_eq!((e.phase, e.row, e.affected.len()), (BatchPhase::Send, None, 0));
        assert_eq!(e.unknown, unknown);
        assert!(e.to_string().contains("arithmetic"), "{e}");
    }
}

/// Formato recusado antes de qualquer linha: solta o lote e vai linha a linha, na mesma transacao.
#[test]
fn a_refused_batch_falls_back_to_one_row_at_a_time() {
    let row = |n: i32, text: &str, last: &[u8]| {
        let blr = [&[5, 2, 4, 0, 4, 0, 8, 0, 7, 0, 14, text.len() as u8, 0, 7, 0, 255, 76][..]].concat();
        let text = [text.as_bytes(), &vec![0; (4 - text.len() % 4) % 4][..]].concat();
        let head = [OP_EXECUTE, STMT, TRANS as u32].map(u32b).concat();
        let values = join(&[u32b(0), u32b(1), vec![0; 4], n.to_be_bytes().to_vec(), text, u32b(0)]);
        let count = join(&[u32b(OP_INFO_SQL), u32b(STMT), u32b(0), xdr(&[ISC_INFO_SQL_RECORDS]), u32b(BUFFER_LEN)]);
        [last, &head, &xdr(&blr), &values, &count].concat()
    };
    let counted = [ISC_INFO_SQL_RECORDS, 8, 0, 14, 4, 0, 1, 0, 0, 0, ISC_INFO_END, ISC_INFO_END];
    let answer = |before: usize| Step::Send(join(&[ok(before + 1), response_buf(0, &counted, &[])]));
    for protocol in [17, 15] {
        let native = protocol >= 16;
        let mut steps = Vec::new();
        if native {
            steps.extend([Step::Expect(join(&[create(3), info()])), Step::Send(join(&[refused(), ok(1)]))]);
        }
        // protocolo 15 nao tem o campo de prazo do execute
        let row = |n, text, last: &[u8]| {
            let bytes = row(n, text, last);
            if native {
                return bytes;
            }
            let cut = bytes.len() - 24 - 4;
            [&bytes[..cut], &bytes[cut + 4..]].concat()
        };
        let close = if native { free(1) } else { vec![] };
        steps.extend([
            Step::Expect(row(1, "a", &close)),
            answer(usize::from(native)),
            Step::Expect(row(2, "bcd", &[])),
            answer(0),
            Step::Expect(end(OP_COMMIT)),
            Step::Send(ok(1)),
            Step::Expect(free(2)),
        ]);
        let (outcome, affected, _) = run_as(Owner::Statement, ISC_INFO_SQL_STMT_INSERT, steps, &ROWS[..2], protocol);
        assert_eq!((outcome.unwrap().affected, affected), (vec![Some(1); 2], Some(2)), "{protocol}");
    }
}

/// Erro linha a linha: aponta a linha, desfaz as de antes e nao manda as de depois.
#[test]
fn one_row_at_a_time_stops_at_the_first_error() {
    let counted = [ISC_INFO_SQL_RECORDS, 8, 0, 14, 4, 0, 1, 0, 0, 0, ISC_INFO_END, ISC_INFO_END];
    let steps = vec![
        Step::Skip,
        Step::Send(join(&[ok(1), response_buf(0, &counted, &[])])),
        Step::Skip,
        Step::Send(join(&[refused(), ok(1)])),
        Step::Expect(end(OP_ROLLBACK)),
        Step::Send(ok(1)),
        Step::Expect(free(2)),
    ];
    let e = run_as(Owner::Statement, ISC_INFO_SQL_STMT_INSERT, steps, &ROWS, 15).0.unwrap_err();
    assert_eq!((e.phase, e.row, e.affected.len()), (BatchPhase::Execute, Some(1), 1));
    assert_eq!((e.transaction, e.unknown), (BatchTransaction::RolledBack, None));
}

/// Lote aceito, mas o pedido que puxa as respostas falhou: erro, sem tentar outro caminho.
#[test]
fn an_accepted_batch_is_never_repeated_another_way() {
    let steps = chain(vec![
        vec![Step::Expect(join(&[create(3), info()])), Step::Send(join(&[ok(1), refused()]))],
        finish(OP_ROLLBACK),
    ]);
    let e = run(steps, &ROWS).0.unwrap_err();
    assert_eq!((e.phase, e.row, e.transaction), (BatchPhase::Open, None, BatchTransaction::RolledBack));
    assert_eq!((e.affected.len(), e.unknown), (0, None));
}

/// Limpezas adiadas de antes, boas ou com erro, nao se confundem com a resposta do lote.
#[test]
fn leftover_cleanup_answers_are_not_taken_for_the_batch() {
    for leftover in [ok(1), refused()] {
        let mut steps = prepared(true, ISC_INFO_SQL_STMT_INSERT);
        steps.extend([
            Step::Expect(join(&[create(3), info()])),
            Step::Send(join(&[leftover, ok(2)])),
            Step::Expect(join(&[messages(&ROWS), exec()])),
            Step::Send(join(&[ok(1), state(&[1, 1, 1], &[], &[])])),
        ]);
        steps.extend(finish(OP_COMMIT));
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        {
            let mut stmt = conn.prepare(SQL).unwrap();
            stmt.test_connection().test_add_lazy_response();
            assert_eq!(stmt.execute_many(ROWS).unwrap().affected.len(), 3);
        }
        drop(conn);
        server.verify();
    }
}

#[test]
fn a_lost_connection_leaves_the_transaction_unknown() {
    // na execucao
    let steps = chain(vec![sent(), vec![Step::Hangup]]);
    let (outcome, _, broken) = run(steps, &ROWS);
    let e = outcome.unwrap_err();
    assert_eq!((e.phase, e.unknown, e.transaction), (BatchPhase::Execute, Some(0..3), BatchTransaction::Unknown));
    assert!(broken);
    // na confirmacao: as linhas sao conhecidas, o destino delas nao
    let steps = chain(vec![
        sent(),
        vec![
            Step::Send(join(&[ok(1), state(&[1, 1, 1], &[], &[])])),
            Step::Expect(join(&[release(), end(OP_COMMIT)])),
            Step::Hangup,
        ],
    ]);
    let (outcome, _, broken) = run(steps, &ROWS);
    let e = outcome.unwrap_err();
    assert_eq!((e.phase, e.affected.len(), e.transaction), (BatchPhase::Finish, 3, BatchTransaction::Unknown));
    assert!(broken);
}

#[test]
fn a_refused_commit_is_rolled_back() {
    for (rollback, transaction) in [(ok(1), BatchTransaction::RolledBack), (refused(), BatchTransaction::Unknown)] {
        let mut steps = chain(vec![
            sent(),
            vec![
                Step::Send(join(&[ok(1), state(&[1, 1, 1], &[], &[])])),
                Step::Expect(join(&[release(), end(OP_COMMIT)])),
                Step::Send(join(&[ok(1), refused()])),
                Step::Expect(end(OP_ROLLBACK)),
                Step::Send(rollback),
            ],
        ]);
        let certain = transaction == BatchTransaction::RolledBack;
        if certain {
            steps.push(Step::Expect(free(2)));
        }
        let (outcome, _, broken) = run(steps, &ROWS);
        let e = outcome.unwrap_err();
        assert_eq!((e.phase, e.row, e.transaction), (BatchPhase::Finish, None, transaction));
        assert_eq!((e.cleanup_error.is_none(), broken), (certain, !certain));
    }
}

/// Soltar o lote falhou depois de tudo certo: as linhas valem, o erro fica no resumo.
#[test]
fn a_failed_release_does_not_change_the_result() {
    let steps = chain(vec![
        sent(),
        vec![
            Step::Send(join(&[ok(1), state(&[1, 1, 1], &[], &[])])),
            Step::Expect(join(&[release(), end(OP_COMMIT)])),
            Step::Send(join(&[refused(), ok(1)])),
            Step::Expect(free(2)),
        ],
    ]);
    let summary = run(steps, &ROWS).0.unwrap();
    assert_eq!(summary.affected.len(), 3);
    assert!(matches!(summary.cleanup_error, Some(Error::FirebirdError(_))));
}

/// Estado incoerente com o que foi enviado: nada do que ele diz vale e a conexao e descartada.
#[test]
fn an_incoherent_state_breaks_the_connection() {
    let mut other_statement = state(&[1, 1, 1], &[], &[]);
    other_statement[7] = 9;
    let mut fewer_counts = state(&[1, 1], &[], &[]);
    fewer_counts[11] = 3;
    let cases = [
        ("de outro statement", other_statement),
        ("contagens a menos", fewer_counts),
        ("linhas a mais", state(&[1, 1, 1, 1], &[], &[])),
        ("linhas a menos sem erro", state(&[1, 1], &[], &[])),
        ("erro que nao e na ultima", state(&[1, 1, 1], &[0], &[])),
        ("dois erros", state(&[1, 1, -1], &[2], &[2])),
        ("contagem de falha no meio", state(&[-1, 1, 1], &[], &[])),
        ("contagem impossivel", state(&[1, -7, 1], &[], &[])),
        ("sucesso sem estado", ok(1)),
    ];
    for (name, answer) in cases {
        let steps = chain(vec![sent(), vec![Step::Send(join(&[ok(1), answer]))]]);
        let (outcome, _, broken) = run(steps, &ROWS);
        let e = outcome.expect_err(name);
        assert_eq!((e.phase, e.unknown, e.transaction), (BatchPhase::Execute, Some(0..3), BatchTransaction::Unknown), "{name}");
        assert!(broken, "{name}");
    }
}

/// Cada execucao leva 128 KB, que o servidor guarda em memoria, ou 2.000 linhas se der mais, sem
/// passar de 12 MB; cada envio, no maximo 1 MB; e ha um commit so no fim. O que conta e o tamanho da
/// linha no servidor, onde todas ocupam o da mais comprida.
#[test]
fn large_batches_are_split_by_the_size_the_server_uses() {
    // 4 + 2 | 2 + texto (+1) + 2, arredondado para multiplo de 8
    for (longest, message, aligned, group, total) in
        [(1, 12, 16, 8192, 9000), (1000, 1010, 1016, 2000, 2100), (32_765, 32_776, 32_776, 383, 400)]
    {
        let long = "x".repeat(longest);
        let rows: Vec<(i32, &str)> = (0..total).map(|i| (i, if i == 0 { &long[..] } else { "y" })).collect();
        let [low, high] = (longest as u16).to_le_bytes();
        let blr = [5, 2, 4, 0, 4, 0, 8, 0, 7, 0, 37, low, high, 7, 0, 255, 76];
        let create = join(&[
            u32b(OP_BATCH_CREATE), u32b(STMT), xdr(&blr), u32b(message), xdr(&[1, 2, 4, 0, 0, 0, 1, 0, 0, 0]),
        ]);
        let mut steps = vec![Step::Expect(join(&[create, info()])), Step::Send(ok(2))];
        for part in rows.chunks(group) {
            let packets: Vec<Vec<u8>> = part.chunks(1024 * 1024 / aligned).map(messages).collect();
            steps.push(Step::Expect(join(&[packets.concat(), exec()])));
            steps.push(Step::Send(join(&[ok(packets.len()), state(&vec![1; part.len()], &[], &[])])));
        }
        steps.extend(finish(OP_COMMIT));
        let (outcome, affected, _) = run(steps, &rows);
        assert_eq!((outcome.unwrap().affected.len(), affected), (rows.len(), Some(rows.len())), "texto de {longest}");
    }
}

/// Servidor que responde a cada pedido (sem respostas adiadas).
#[test]
fn without_deferred_answers_each_request_is_confirmed_before_the_next() {
    let mut steps = vec![
        Step::Expect(join(&[u32b(OP_ALLOCATE_STATEMENT), u32b(0)])),
        Step::Send(response(STMT, &[])),
        Step::Expect(prepare_request(STMT as i32, TRANS, SQL)),
        Step::Send(response_buf(0, &describe(ISC_INFO_SQL_STMT_INSERT), &[])),
    ];
    for request in [create(3), messages(&ROWS)] {
        steps.extend([Step::Expect(request), Step::Send(ok(1))]);
    }
    steps.extend([
        Step::Expect(exec()),
        Step::Send(state(&[1, 1, 1], &[], &[])),
        Step::Expect(join(&[release(), info()])),
        Step::Send(ok(2)),
        Step::Expect(free(2)),
        Step::Send(ok(1)),
    ]);
    let server = FakeServer::new(steps);
    let mut conn = server.connection();
    conn.test_no_lazy();
    assert_eq!(conn._prepare(SQL, Some(TRANS), false).unwrap().execute_many(ROWS).unwrap().affected.len(), 3);
    drop(conn);
    server.verify();
}

// ---- o que e recusado antes de enviar ----

#[test]
fn statements_that_cannot_run_in_a_batch_are_refused_before_sending() {
    for stmt_type in [ISC_INFO_SQL_STMT_SELECT, ISC_INFO_SQL_STMT_SELECT_FOR_UPD, ISC_INFO_SQL_STMT_DDL, ISC_INFO_SQL_STMT_COMMIT] {
        let steps = vec![Step::Expect(free(2))];
        let e = run_as(Owner::Explicit, stmt_type, steps, &ROWS, 17).0.unwrap_err();
        assert_eq!((e.phase, e.transaction), (BatchPhase::Prepare, BatchTransaction::LeftToCaller), "{stmt_type}");
    }
}

/// Trabalho pendente de outro statement: a chamada nao pode confirmar nem desfazer por ele.
#[test]
fn autocommit_over_pending_work_is_refused() {
    let mut steps = prepared(false, ISC_INFO_SQL_STMT_INSERT);
    steps.push(Step::Expect(free(2)));
    let server = FakeServer::new(steps);
    let mut conn = server.connection();
    conn.test_set_default(TRANS);
    conn.mark_dirty();
    let e = conn.prepare(SQL).unwrap().execute_many(ROWS).unwrap_err();
    assert_eq!((e.phase, e.transaction), (BatchPhase::Prepare, BatchTransaction::LeftToCaller));
    assert_eq!(conn.test_default_handle(), TRANS);
    conn.test_set_default(-1);
    drop(conn);
    server.verify();
}

/// Linha invalida: apontada, nada enviado, e a transacao aberta pelo prepare nao sobra.
#[test]
fn an_invalid_row_is_pointed_out_before_anything_is_sent() {
    let short: Vec<&dyn ToSqlParam> = vec![&1i32];
    let full: Vec<&dyn ToSqlParam> = vec![&1i32, &"a"];
    let too_long = "x".repeat(70_000);
    let too_long = &too_long[..];
    let invalid: Vec<&dyn ToSqlParam> = vec![&1i32, &too_long];
    for bad in [&short, &invalid] {
        let mut steps = prepared(true, ISC_INFO_SQL_STMT_INSERT);
        steps.extend([Step::Expect(end(OP_ROLLBACK)), Step::Send(ok(1)), Step::Expect(free(2))]);
        let server = FakeServer::new(steps);
        let mut conn = server.connection();
        let e = conn.prepare(SQL).unwrap().execute_many([&full[..], &bad[..]]).unwrap_err();
        assert_eq!((e.phase, e.row, e.transaction), (BatchPhase::Prepare, Some(1), BatchTransaction::RolledBack));
        assert!(matches!(e.error, Error::ParamError(_)), "{e:?}");
        assert_eq!(conn.test_default_handle(), -1);
        drop(conn);
        server.verify();
    }
}

#[test]
fn no_rows_is_a_success_that_does_nothing() {
    let steps = vec![Step::Expect(end(OP_ROLLBACK)), Step::Send(ok(1)), Step::Expect(free(2))];
    let (outcome, affected, _) = run(steps, &[]);
    assert_eq!((outcome.unwrap().affected.len(), affected), (0, Some(0)));
}

/// Uma linha so nao compensa abrir o lote.
#[test]
fn a_single_row_uses_the_ordinary_execute() {
    let counted = [ISC_INFO_SQL_RECORDS, 8, 0, 14, 4, 0, 1, 0, 0, 0, ISC_INFO_END, ISC_INFO_END];
    let steps = vec![
        Step::Skip,
        Step::Send(join(&[ok(1), response_buf(0, &counted, &[])])),
        Step::Expect(end(OP_COMMIT)),
        Step::Send(ok(1)),
        Step::Expect(free(2)),
    ];
    assert_eq!(run(steps, &ROWS[..1]).0.unwrap().affected, [Some(1)]);
}
