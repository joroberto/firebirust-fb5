//! Servidor falso com ROTEIRO, para testes sem Firebird: le e confere cada pedido, byte a byte,
//! antes de soltar a resposta. Pedido diferente, adiantado (antes da resposta que ele deveria
//! esperar) ou a mais reprova o teste em [`FakeServer::verify`].

use crate::wirechannel::WireChannel;
use crate::wireprotocol::WireProtocol;
use crate::wireprotocol::fluxo_de_fio::u32b;
use crate::conn_params::ConnParams;
use crate::{Connection, OP_DETACH, PTYPE_LAZY_SEND};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Quanto o servidor espera por um pedido que o cliente ficou devendo.
const REQUEST_LIMIT: Duration = Duration::from_secs(3);
/// Janela em que um pedido adiantado e percebido antes de a resposta sair.
const EARLY_WINDOW: Duration = Duration::from_millis(15);

pub(crate) enum Step {
    /// O cliente tem de mandar exatamente estes bytes (um ou mais pedidos no mesmo envio).
    Expect(Vec<u8>),
    /// Le o que vier (pedido que o teste nao confere).
    Skip,
    Send(Vec<u8>),
    /// Um byte por vez: o cliente ve a resposta partida em todos os pontos possiveis.
    SendByteByByte(Vec<u8>),
    /// Fica calado por este tempo.
    Pause(Duration),
    /// Derruba a conexao.
    Hangup,
    /// O cliente fecha o socket sem mandar mais nada, nem o detach.
    Closed,
}

pub(crate) struct FakeServer {
    port: u16,
    script: JoinHandle<Result<(), String>>,
}

impl FakeServer {
    pub(crate) fn new(steps: Vec<Step>) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = thread::spawn(move || {
            let (stream, _) = listener.accept().map_err(|e| e.to_string())?;
            run(stream, steps)
        });
        FakeServer { port, script }
    }

    /// Falha se algum passo do roteiro nao aconteceu como previsto. Chame depois de soltar a
    /// conexao: o servidor so termina quando o cliente desliga.
    pub(crate) fn verify(self) {
        if let Err(problem) = self.script.join().expect("servidor falso entrou em panic") {
            panic!("{problem}");
        }
    }

    pub(crate) fn wire(&self) -> WireProtocol {
        let (params, options) = self.target("");
        WireProtocol::new(&params, &options).unwrap()
    }

    pub(crate) fn channel(&self, socket_timeout: Duration) -> WireChannel {
        WireChannel::new("127.0.0.1", self.port, None, Some(socket_timeout)).unwrap()
    }

    /// Conexao "ja aberta" no protocolo 17 com respostas adiadas (lazy), como no Firebird 5.
    pub(crate) fn connection(&self) -> Connection {
        self.connection_with("")
    }

    /// Como `connection`, com mais opcoes na URL (`"&fetch_size=1000"`).
    pub(crate) fn connection_with(&self, extra: &str) -> Connection {
        let (params, options) = self.target(extra);
        let mut wire = WireProtocol::new(&params, &options).unwrap();
        wire.protocol_version = 17;
        wire.accept_type = PTYPE_LAZY_SEND;
        wire.db_handle = 0;
        Connection::for_test(wire, params, options)
    }

    fn target(&self, extra: &str) -> (ConnParams, HashMap<String, String>) {
        let port = self.port;
        ConnParams::from_url(&format!("firebird://u:p@127.0.0.1:{port}/db?socket_timeout=3{extra}")).unwrap()
    }
}

fn run(mut stream: TcpStream, steps: Vec<Step>) -> Result<(), String> {
    stream.set_nodelay(true).map_err(|e| e.to_string())?;
    let mut answers = steps.iter().skip(1).map(|s| matches!(s, Step::Send(_) | Step::SendByteByByte(_)));
    for (index, step) in steps.iter().enumerate() {
        let answer_follows = answers.next().unwrap_or(false);
        match step {
            Step::Expect(expected) => {
                stream.set_read_timeout(Some(REQUEST_LIMIT)).unwrap();
                let mut received = Vec::new();
                while received.len() < expected.len() {
                    let mut chunk = vec![0u8; expected.len() - received.len()];
                    match stream.read(&mut chunk) {
                        Ok(0) => return Err(mismatch(index, "o cliente desligou", expected, &received)),
                        Ok(n) => received.extend_from_slice(&chunk[..n]),
                        Err(e) => {
                            return Err(mismatch(index, &format!("faltou pedido ({e})"), expected, &received));
                        }
                    }
                }
                if received != *expected {
                    return Err(mismatch(index, "pedido diferente", expected, &received));
                }
                if answer_follows {
                    stream.set_read_timeout(Some(EARLY_WINDOW)).unwrap();
                    let mut early = [0u8; 256];
                    if let Ok(n) = stream.peek(&mut early)
                        && n > 0
                    {
                        return Err(mismatch(index, "pedido adiantado depois deste", expected, &early[..n]));
                    }
                }
            }
            Step::Skip => {
                stream.set_read_timeout(Some(REQUEST_LIMIT)).unwrap();
                let mut chunk = [0u8; 65536];
                match stream.read(&mut chunk) {
                    Ok(n) if n > 0 => {}
                    other => return Err(format!("passo {index}: nenhum pedido chegou: {other:?}")),
                }
            }
            Step::Send(bytes) => stream.write_all(bytes).map_err(|e| format!("passo {index}: {e}"))?,
            Step::SendByteByByte(bytes) => {
                for byte in bytes {
                    stream.write_all(&[*byte]).map_err(|e| format!("passo {index}: {e}"))?;
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Step::Pause(time) => thread::sleep(*time),
            Step::Hangup => return Ok(()),
            Step::Closed => {
                stream.set_read_timeout(Some(REQUEST_LIMIT)).unwrap();
                let mut chunk = [0u8; 256];
                return match stream.read(&mut chunk) {
                    Ok(0) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => Ok(()),
                    Ok(n) => Err(format!("passo {index}: ainda chegou {}", words(&chunk[..n]))),
                    Err(e) => Err(format!("passo {index}: o cliente nao fechou: {e}")),
                };
            }
        }
    }
    // Fim do roteiro: so o detach da conexao que esta sendo solta pode chegar.
    stream.set_read_timeout(Some(REQUEST_LIMIT)).unwrap();
    let mut extra = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                extra.extend_from_slice(&chunk[..n]);
                if extra.len() == 8 && extra[..4] == u32b(OP_DETACH)[..] {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == ErrorKind::ConnectionReset => break,
            Err(e) => return Err(format!("o cliente nao desligou no fim do roteiro: {e}")),
        }
    }
    if extra.is_empty() {
        Ok(())
    } else {
        Err(format!("pedido fora do roteiro: {}", words(&extra)))
    }
}

fn mismatch(index: usize, what: &str, expected: &[u8], received: &[u8]) -> String {
    format!("passo {index}: {what}\n  esperado {}\n  recebido {}", words(expected), words(received))
}

/// Bytes em palavras de 4, como o protocolo os alinha.
fn words(bytes: &[u8]) -> String {
    bytes.chunks(4).map(hex::encode).collect::<Vec<_>>().join(" ")
}

pub(crate) fn join(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}
