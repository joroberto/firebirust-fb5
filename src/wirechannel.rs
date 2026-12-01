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

use super::compression::WireCompressor;
use super::crypt_translater::{Arc4, ChaCha, CryptTranslator};
use super::error::Error;
use digest::Digest;
use sha2::Sha256;
use std::collections::VecDeque;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub struct WireChannel {
    stream: TcpStream,  // Keep reference for timeout control
    /// Prazo de leitura/escrita configurado na conexao (None = sem prazo); um
    /// `set_read_timeout` temporario volta para este valor, nao para "sem prazo".
    socket_timeout: Option<Duration>,
    /// Qualquer falha de leitura/escrita (ou desalinhamento do protocolo) deixa o canal
    /// inutilizavel: os `Drop` de transacao/statement/conexao nao tentam mais falar com ele
    /// (cada tentativa esperaria mais um prazo inteiro de socket).
    io_failed: bool,
    /// `wait_for_event` espera de proposito com prazo curto: timeout ali nao e falha.
    tolerate_timeout: bool,
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    read_buf: VecDeque<u8>,  // VecDeque for O(1) pop_front
    read_trans: Option<Box<dyn CryptTranslator>>,
    write_trans: Option<Box<dyn CryptTranslator>>,
    compressor: Option<WireCompressor>,
    compressed: bool,
}

impl WireChannel {
    /// `connect_timeout`: prazo por endereco para abrir o TCP; `socket_timeout`: prazo de cada
    /// leitura e escrita no socket (None = comportamento antigo, sem prazo). Ambos opcionais
    /// pela URL (`?connect_timeout=15&socket_timeout=30`, em segundos).
    pub fn new(
        host: &str,
        port: u16,
        connect_timeout: Option<Duration>,
        socket_timeout: Option<Duration>,
    ) -> Result<WireChannel, Error> {
        let stream = match connect_timeout {
            None => TcpStream::connect(format!("{}:{}", host, port))?,
            Some(limit) => {
                let mut last: Option<std::io::Error> = None;
                let mut connected = None;
                for address in format!("{}:{}", host, port).to_socket_addrs()? {
                    match TcpStream::connect_timeout(&address, limit) {
                        Ok(s) => {
                            connected = Some(s);
                            break;
                        }
                        Err(e) => last = Some(e),
                    }
                }
                connected.ok_or_else(|| {
                    last.unwrap_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, "no address resolved")
                    })
                })?
            }
        };
        stream.set_read_timeout(socket_timeout)?;
        stream.set_write_timeout(socket_timeout)?;
        // CRITICAL: Disable Nagle's algorithm for low-latency operations
        stream.set_nodelay(true)?;
        // Buffer size matching fbclient's MAX_DATA_HW (32KB)
        const BUFFER_SIZE: usize = 32768;
        let reader = BufReader::with_capacity(BUFFER_SIZE, stream.try_clone()?);
        let writer = BufWriter::with_capacity(BUFFER_SIZE, stream.try_clone()?);
        Ok(WireChannel {
            stream,
            socket_timeout,
            io_failed: false,
            tolerate_timeout: false,
            reader,
            writer,
            read_buf: VecDeque::with_capacity(BUFFER_SIZE),
            read_trans: None,
            write_trans: None,
            compressor: None,
            compressed: false,
        })
    }

    /// Set read timeout for the underlying socket
    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> Result<(), Error> {
        self.apply_read_timeout(timeout)?;
        Ok(())
    }

    /// O leitor e o escritor usam copias (`try_clone`) do socket; no Windows uma mudanca de
    /// prazo feita so na copia original nao chega a elas. Aplica nas tres.
    fn apply_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.stream.set_read_timeout(timeout)?;
        self.reader.get_ref().set_read_timeout(timeout)?;
        self.writer.get_ref().set_read_timeout(timeout)
    }

    fn apply_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.stream.set_write_timeout(timeout)?;
        self.reader.get_ref().set_write_timeout(timeout)?;
        self.writer.get_ref().set_write_timeout(timeout)
    }

    /// Volta ao prazo de leitura da conexao (depois de um `set_read_timeout` temporario).
    pub fn restore_read_timeout(&self) -> Result<(), Error> {
        self.apply_read_timeout(self.socket_timeout)?;
        Ok(())
    }

    /// O canal ja falhou (I/O ou protocolo): nao falar mais com ele.
    pub fn is_failed(&self) -> bool {
        self.io_failed
    }

    /// Marca o canal como inutilizavel (resposta fora do protocolo: o fluxo nao e confiavel).
    pub fn mark_failed(&mut self) {
        self.io_failed = true;
        // Nada do que sobrou no fio/nos buffers vale mais.
        self.read_buf.clear();
    }

    fn dead() -> Error {
        Error::IoError(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "canal de rede inutilizado por falha anterior",
        ))
    }

    pub fn set_tolerate_timeout(&mut self, tolerate: bool) {
        self.tolerate_timeout = tolerate;
    }

    /// Prazo curto de leitura e escrita para limpeza (`Drop`) de conexao saudavel.
    pub fn set_cleanup_timeout(&self, limit: Duration) {
        let _ = self.apply_read_timeout(Some(limit));
        let _ = self.apply_write_timeout(Some(limit));
    }

    /// Volta aos prazos configurados na conexao (leitura e escrita).
    pub fn restore_timeouts(&self) {
        let _ = self.apply_read_timeout(self.socket_timeout);
        let _ = self.apply_write_timeout(self.socket_timeout);
    }

    fn note_failure(&mut self, error: &Error) {
        if let Error::IoError(io) = error
            && self.tolerate_timeout
            && matches!(
                io.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        {
            return;
        }
        self.io_failed = true;
        self.read_buf.clear();
    }

    pub fn read(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        if self.io_failed {
            return Err(Self::dead());
        }
        let result = self.read_raw(n);
        if let Err(e) = &result {
            self.note_failure(e);
        }
        result
    }

    pub fn write(&mut self, buf: &[u8]) -> Result<(), Error> {
        if self.io_failed {
            return Err(Self::dead());
        }
        let result = self.write_raw(buf);
        if let Err(e) = &result {
            self.note_failure(e);
        }
        result
    }

    pub fn flush(&mut self) -> Result<(), Error> {
        if self.io_failed {
            return Err(Self::dead());
        }
        let result = self.flush_raw();
        if let Err(e) = &result {
            self.note_failure(e);
        }
        result
    }

    /// Enable wire compression
    pub fn enable_compression(&mut self) {
        self.compressor = Some(WireCompressor::new());
        self.compressed = true;
    }

    /// Check if compression is enabled
    pub fn is_compressed(&self) -> bool {
        self.compressed
    }

    pub fn set_crypt_key(&mut self, plugin: &[u8], key: &[u8], nonce: &[u8]) -> Result<(), Error> {
        let bad = |m: &'static str| {
            Error::FirebirdError(crate::error::FirebirdError::new(m, 0))
        };
        if plugin == b"ChaCha64" || plugin == b"ChaCha" {
            let mut hasher = Sha256::new();
            hasher.update(&key);
            let key = &hasher.finalize().to_vec();
            self.read_trans = Some(Box::new(ChaCha::new(key, nonce).map_err(bad)?));
            self.write_trans = Some(Box::new(ChaCha::new(key, nonce).map_err(bad)?));
        } else if plugin == b"Arc4" {
            self.read_trans = Some(Box::new(Arc4::new(key).map_err(bad)?));
            self.write_trans = Some(Box::new(Arc4::new(key).map_err(bad)?));
        }
        Ok(())
    }

    fn read_raw(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        // Fill buffer if needed
        while self.read_buf.len() < n {
            let mut input_buf = [0u8; 8192];
            let ln = self.reader.read(&mut input_buf)?;
            if ln == 0 {
                return Err(Error::IoError(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Connection closed",
                )));
            }

            // Apply decryption first if enabled
            let decrypted = if let Some(ref mut trans) = self.read_trans {
                trans.translate(&input_buf[..ln]).to_vec()
            } else {
                input_buf[..ln].to_vec()
            };

            // Then apply decompression if enabled
            let data = if self.compressed {
                if let Some(ref mut comp) = self.compressor {
                    comp.decompress(&decrypted)?
                } else {
                    decrypted
                }
            } else {
                decrypted
            };

            self.read_buf.extend(&data);
        }

        // Efficient extraction using drain - O(n) instead of O(n²)
        let v: Vec<u8> = self.read_buf.drain(..n).collect();
        Ok(v)
    }

    fn write_raw(&mut self, buf: &[u8]) -> Result<(), Error> {
        // Apply compression first if enabled
        let compressed = if self.compressed {
            if let Some(ref mut comp) = self.compressor {
                comp.compress(buf)?
            } else {
                buf.to_vec()
            }
        } else {
            buf.to_vec()
        };

        // Then apply encryption if enabled
        if let Some(ref mut trans) = self.write_trans {
            self.writer.write_all(&*trans.translate(&compressed))?;
        } else {
            self.writer.write_all(&compressed)?;
        }
        Ok(())
    }

    fn flush_raw(&mut self) -> Result<(), Error> {
        self.writer.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod prazo_e_protocolo {
    use crate::{Connection, Error};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Servidor que aceita, le o pedido de conexao e depois so executa `reply`.
    fn fake_server(reply: impl FnOnce(&mut std::net::TcpStream) + Send + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                reply(&mut stream);
            }
        });
        port
    }

    #[test]
    fn socket_timeout_turns_a_silent_server_into_an_error() {
        // O servidor recebe o pedido e nunca responde (rede meio aberta).
        let port = fake_server(|_stream| thread::sleep(Duration::from_secs(8)));
        let started = Instant::now();
        let result = Connection::connect(&format!(
            "firebird://u:p@127.0.0.1:{port}/db?connect_timeout=2&socket_timeout=1"
        ));
        assert!(matches!(result, Err(Error::IoError(_))));
        assert!(started.elapsed() < Duration::from_secs(6), "{:?}", started.elapsed());
    }

    #[test]
    fn unsupported_auth_plugin_is_an_error_not_a_panic() {
        // op_accept_data com plugin "Foo": antes era `assert!` (panic).
        let port = fake_server(|stream| {
            let mut reply = Vec::new();
            reply.extend_from_slice(&94u32.to_be_bytes()); // op_accept_data
            reply.extend_from_slice(&[0, 0, 0, 17]); // 3 bytes + versao de protocolo
            reply.extend_from_slice(&1u32.to_be_bytes()); // arquitetura
            reply.extend_from_slice(&5u32.to_be_bytes()); // tipo aceito (lazy send)
            reply.extend_from_slice(&0u32.to_be_bytes()); // dados de autenticacao: vazio
            reply.extend_from_slice(&3u32.to_be_bytes()); // nome do plugin
            reply.extend_from_slice(b"Foo\0");
            reply.extend_from_slice(&0u32.to_be_bytes()); // nao autenticado
            reply.extend_from_slice(&0u32.to_be_bytes()); // sem chaves
            let _ = stream.write_all(&reply);
            thread::sleep(Duration::from_secs(2));
        });
        let result = Connection::connect(&format!("firebird://u:p@127.0.0.1:{port}/db?socket_timeout=3"));
        match result {
            Err(Error::FirebirdError(e)) => assert!(e.message.contains("plugin")),
            Err(other) => panic!("outro erro: {other:?}"),
            Ok(_) => panic!("conectou"),
        }
    }
}
