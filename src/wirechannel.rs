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
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

/// Tamanho normal do buffer de leitura (e do de bytes crus, com compressao).
const READ_BUFFER_SIZE: usize = 64 * 1024;
/// Buffer que cresceu alem disto por causa de um valor grande volta ao normal na leitura seguinte.
const READ_BUFFER_KEEP: usize = 256 * 1024;

pub struct WireChannel {
    /// Partilhado com quem precise derruba-lo de fora (ver `worker`).
    stream: Arc<TcpStream>,
    /// Prazo de leitura/escrita configurado na conexao (None = sem prazo); um
    /// `set_read_timeout` temporario volta para este valor, nao para "sem prazo".
    socket_timeout: Option<Duration>,
    /// Qualquer falha de leitura/escrita (ou desalinhamento do protocolo) deixa o canal
    /// inutilizavel: os `Drop` de transacao/statement/conexao nao tentam mais falar com ele
    /// (cada tentativa esperaria mais um prazo inteiro de socket).
    io_failed: bool,
    /// `wait_for_event` espera de proposito com prazo curto: timeout ali nao e falha.
    tolerate_timeout: bool,
    /// Bytes prontos (decifrados e descomprimidos) em `read_buf[read_pos..read_end]`.
    read_buf: Vec<u8>,
    read_pos: usize,
    read_end: usize,
    /// Bytes ainda comprimidos do ultimo `recv`; so existe com compressao.
    packed_buf: Vec<u8>,
    /// Bytes de saida, ja comprimidos e cifrados, a espera do `flush`.
    out_buf: Vec<u8>,
    read_trans: Option<Box<dyn CryptTranslator>>,
    write_trans: Option<Box<dyn CryptTranslator>>,
    compressor: Option<WireCompressor>,
    compressed: bool,
    /// Quantos envios ao socket ja houve (os testes conferem o que vai junto).
    #[cfg(test)]
    pub(crate) sends: usize,
}

impl WireChannel {
    /// `connect_timeout`: prazo por endereco para abrir o TCP; `socket_timeout`: prazo de cada
    /// leitura e escrita no socket (None = comportamento antigo, sem prazo). Ambos opcionais
    /// pela URL (`?connect_timeout=15&socket_timeout=30`, em segundos). O prazo recomeca quando
    /// passa algum dado: em Linux um envio grande a quem parou de ler foi cortado em 3 prazos.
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
        Ok(WireChannel {
            stream: Arc::new(stream),
            socket_timeout,
            io_failed: false,
            tolerate_timeout: false,
            read_buf: vec![0; READ_BUFFER_SIZE],
            read_pos: 0,
            read_end: 0,
            packed_buf: Vec::new(),
            out_buf: Vec::new(),
            read_trans: None,
            write_trans: None,
            compressor: None,
            compressed: false,
            #[cfg(test)]
            sends: 0,
        })
    }

    pub(crate) fn stream(&self) -> &Arc<TcpStream> {
        &self.stream
    }

    /// Set read timeout for the underlying socket
    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> Result<(), Error> {
        self.stream.set_read_timeout(timeout)?;
        Ok(())
    }

    /// Volta ao prazo de leitura da conexao (depois de um `set_read_timeout` temporario).
    pub fn restore_read_timeout(&self) -> Result<(), Error> {
        self.set_read_timeout(self.socket_timeout)
    }

    /// O canal ja falhou (I/O ou protocolo): nao falar mais com ele.
    pub fn is_failed(&self) -> bool {
        self.io_failed
    }

    /// Marca o canal como inutilizavel (resposta fora do protocolo: o fluxo nao e confiavel).
    pub fn mark_failed(&mut self) {
        self.io_failed = true;
        // Nada do que sobrou no fio/nos buffers vale mais.
        self.discard();
    }

    fn discard(&mut self) {
        self.read_pos = 0;
        self.read_end = 0;
        self.out_buf.clear();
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
        let _ = self.stream.set_read_timeout(Some(limit));
        let _ = self.stream.set_write_timeout(Some(limit));
    }

    /// Quem nao configurou prazo de socket ganha um, so ate `restore_timeouts`: leitura do resto
    /// de respostas que ja nao interessam.
    pub fn ensure_read_timeout(&self, limit: Duration) {
        if self.socket_timeout.is_none() {
            let _ = self.stream.set_read_timeout(Some(limit));
        }
    }

    /// Idem, para um envio que pode encontrar o servidor ocupado respondendo.
    pub fn ensure_write_timeout(&self, limit: Duration) {
        if self.socket_timeout.is_none() {
            let _ = self.stream.set_write_timeout(Some(limit));
        }
    }

    /// Volta aos prazos configurados na conexao (leitura e escrita).
    pub fn restore_timeouts(&self) {
        let _ = self.stream.set_read_timeout(self.socket_timeout);
        let _ = self.stream.set_write_timeout(self.socket_timeout);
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
        self.discard();
    }

    pub fn read(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        self.view(n).map(<[u8]>::to_vec)
    }

    /// Os proximos `n` bytes, sem copia: a fatia vale ate a proxima chamada ao canal.
    pub fn view(&mut self, n: usize) -> Result<&[u8], Error> {
        self.take(n, 0)
    }

    /// Como `view`, consumindo tambem o enchimento ate multiplo de 4 (XDR).
    pub fn view_aligned(&mut self, n: usize) -> Result<&[u8], Error> {
        self.take(n, (4 - n % 4) % 4)
    }

    fn take(&mut self, n: usize, padding: usize) -> Result<&[u8], Error> {
        if self.io_failed {
            return Err(Self::dead());
        }
        let Some(total) = n.checked_add(padding) else {
            self.mark_failed();
            return Err(Error::FirebirdError(crate::error::FirebirdError::new(
                "comprimento do fio acima do limite",
                0,
            )));
        };
        if let Err(e) = self.fill(total) {
            self.note_failure(&e);
            return Err(e);
        }
        // So anda depois de os bytes terem chegado: um prazo vencido no meio nao perde nada.
        let start = self.read_pos;
        self.read_pos += total;
        Ok(&self.read_buf[start..start + n])
    }

    #[cfg(test)]
    fn buffered_capacity(&self) -> usize {
        self.read_buf.capacity()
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

    /// Garante `n` bytes prontos a partir de `read_pos`.
    fn fill(&mut self, n: usize) -> Result<(), Error> {
        if self.read_end - self.read_pos >= n {
            return Ok(());
        }
        // Unico ponto em que o conteudo muda de lugar: aqui nao ha fatia emprestada.
        self.read_buf.copy_within(self.read_pos..self.read_end, 0);
        self.read_end -= self.read_pos;
        self.read_pos = 0;
        let size = n.next_power_of_two().max(READ_BUFFER_SIZE);
        if self.read_buf.len() < size {
            self.read_buf.resize(size, 0);
        } else if self.read_buf.len() > READ_BUFFER_KEEP && size <= READ_BUFFER_KEEP && self.read_end <= size {
            self.read_buf.truncate(size);
            self.read_buf.shrink_to_fit();
        }
        while self.read_end < n {
            self.receive()?;
        }
        Ok(())
    }

    /// Um `recv` do socket: decifra (cada byte uma vez so) e, com compressao, descomprime.
    fn receive(&mut self) -> Result<(), Error> {
        if self.compressed {
            self.packed_buf.resize(READ_BUFFER_SIZE, 0);
            let received = Self::recv(&self.stream, &mut self.packed_buf)?;
            let mut packed = &mut self.packed_buf[..received];
            if let Some(cipher) = &mut self.read_trans {
                cipher.apply(packed);
            }
            let Some(compressor) = &mut self.compressor else {
                return Err(Self::dead());
            };
            loop {
                if self.read_end == self.read_buf.len() {
                    self.read_buf.resize(self.read_buf.len() * 2, 0);
                }
                let room = &mut self.read_buf[self.read_end..];
                let (used, made) = compressor.decompress_slice(packed, room)?;
                let full = made == room.len();
                self.read_end += made;
                packed = &mut packed[used..];
                if packed.is_empty() && !full {
                    return Ok(());
                }
            }
        }
        let received = Self::recv(&self.stream, &mut self.read_buf[self.read_end..])?;
        let fresh = self.read_end..self.read_end + received;
        self.read_end = fresh.end;
        if let Some(cipher) = &mut self.read_trans {
            cipher.apply(&mut self.read_buf[fresh]);
        }
        Ok(())
    }

    fn recv(mut stream: &TcpStream, room: &mut [u8]) -> Result<usize, Error> {
        match stream.read(room)? {
            0 => Err(Error::IoError(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Connection closed",
            ))),
            n => Ok(n),
        }
    }

    fn write_raw(&mut self, buf: &[u8]) -> Result<(), Error> {
        let start = self.out_buf.len();
        match &mut self.compressor {
            Some(compressor) if self.compressed => compressor.compress_into(buf, &mut self.out_buf)?,
            _ => self.out_buf.extend_from_slice(buf),
        }
        if let Some(cipher) = &mut self.write_trans {
            cipher.apply(&mut self.out_buf[start..]);
        }
        Ok(())
    }

    fn flush_raw(&mut self) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.sends += 1;
        }
        let sent = (&*self.stream).write_all(&self.out_buf);
        self.out_buf.clear();
        self.out_buf.shrink_to(READ_BUFFER_KEEP);
        Ok(sent?)
    }
}

#[cfg(test)]
mod leitura {
    use super::*;
    use crate::fake_server::{FakeServer, Step};
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::time::Instant;

    const LIMIT: Duration = Duration::from_secs(3);
    const KEY: &[u8] = b"chave da sessao";

    fn ciphered(plain: &[u8]) -> Vec<u8> {
        let key = Sha256::digest(KEY).to_vec();
        ChaCha::new(&key, &[7u8; 12]).unwrap().translate(plain)
    }

    fn channel(server: &FakeServer, cipher: bool) -> WireChannel {
        let mut channel = server.channel(LIMIT);
        if cipher {
            channel.set_crypt_key(b"ChaCha", KEY, &[7u8; 12]).unwrap();
        }
        channel
    }

    /// Quem para de ler enche os buffers: o envio seguinte tem de acabar em erro, pelo prazo do socket.
    #[test]
    fn a_server_that_stops_reading_ends_a_long_send_by_the_socket_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut channel = WireChannel::new("127.0.0.1", port, None, Some(Duration::from_secs(1))).unwrap();
        let _silent = listener.accept().unwrap();
        // O Windows aceita um envio de qualquer tamanho enquanto o buffer nao encheu: um depois do outro.
        let (mut started, block) = (Instant::now(), vec![7; 1 << 20]);
        let mut send = || {
            started = Instant::now();
            channel.write(&block).and_then(|_| channel.flush())
        };
        let e = (0..256).find_map(|_| send().err()).expect("256 MB sem ninguem ler");
        eprintln!("envio cortado em {:?}: {e:?}", started.elapsed());
        assert!(matches!(&e, Error::IoError(io) if matches!(io.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)), "{e:?}");
        assert!(started.elapsed() < Duration::from_secs(6), "{:?}", started.elapsed());
        assert!(channel.flush().is_err(), "o canal nao serve mais");
    }

    /// Metade do opcode, prazo vencido (espera de evento) e a outra metade: cada byte e decifrado
    /// UMA vez e nada se perde.
    #[test]
    fn a_tolerated_timeout_in_the_middle_of_a_word_loses_nothing() {
        for cipher in [false, true] {
            let plain = [0u8, 0, 0, 52, 0, 0, 0, 7];
            let wire = if cipher { ciphered(&plain) } else { plain.to_vec() };
            let server = FakeServer::new(vec![
                Step::Send(wire[..2].to_vec()),
                Step::Pause(Duration::from_millis(250)),
                Step::Send(wire[2..].to_vec()),
            ]);
            let mut channel = channel(&server, cipher);
            channel.set_tolerate_timeout(true);
            channel.set_read_timeout(Some(Duration::from_millis(80))).unwrap();
            assert!(matches!(channel.view(4), Err(Error::IoError(_))));
            assert!(!channel.is_failed());
            channel.set_tolerate_timeout(false);
            channel.restore_read_timeout().unwrap();
            assert_eq!(channel.view(4).unwrap(), &plain[..4]);
            assert_eq!(channel.view(4).unwrap(), &plain[4..]);
        }
    }

    #[test]
    fn an_empty_view_never_waits_for_the_socket_and_padding_is_consumed() {
        let server = FakeServer::new(vec![Step::Send(b"abcde\0\0\0fghi".to_vec()), Step::Pause(LIMIT)]);
        let mut channel = channel(&server, false);
        let started = Instant::now();
        assert_eq!(channel.view(0).unwrap(), b"");
        assert_eq!(channel.view_aligned(0).unwrap(), b"");
        assert_eq!(channel.view_aligned(5).unwrap(), b"abcde");
        assert_eq!(channel.view_aligned(4).unwrap(), b"fghi");
        assert_eq!(channel.view(0).unwrap(), b"");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(channel.view_aligned(usize::MAX), Err(Error::FirebirdError(_))));
    }

    /// Valor muito maior que o buffer, partido em qualquer lugar: chega inteiro, o que vem depois
    /// segue alinhado e o buffer volta ao tamanho normal.
    #[test]
    fn a_huge_value_is_read_whole_and_the_buffer_shrinks_back() {
        let big: Vec<u8> = (0..600_001u32).map(|i| (i % 251) as u8).collect();
        for (cipher, compress) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut plain = big.clone();
            plain.extend([0, 0, 0]); // enchimento
            plain.extend(b"fim!");
            let mut wire = plain;
            if compress {
                let mut out = Vec::new();
                WireCompressor::new().compress_into(&wire, &mut out).unwrap();
                wire = out;
            }
            if cipher {
                wire = ciphered(&wire);
            }
            let server = FakeServer::new(vec![Step::Send(wire), Step::Hangup]);
            let mut channel = channel(&server, cipher);
            if compress {
                channel.enable_compression();
            }
            assert!(channel.view_aligned(big.len()).unwrap() == &big[..], "{cipher} {compress}");
            assert_eq!(channel.view(4).unwrap(), b"fim!");
            assert!(channel.view(1).is_err()); // nada mais: o servidor desliga
            assert!(channel.buffered_capacity() <= READ_BUFFER_KEEP, "{}", channel.buffered_capacity());
        }
    }

    #[test]
    fn what_is_written_arrives_ciphered_and_compressed_in_order() {
        let requests: [&[u8]; 3] = [b"um pedido", &[5u8; 70_000], b"outro"];
        for (cipher, compress) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut compressor = WireCompressor::new();
            let mut wire = Vec::new();
            for request in requests {
                if compress {
                    compressor.compress_into(request, &mut wire).unwrap();
                } else {
                    wire.extend_from_slice(request);
                }
            }
            if cipher {
                wire = ciphered(&wire);
            }
            let server = FakeServer::new(vec![Step::Expect(wire)]);
            let mut channel = channel(&server, cipher);
            if compress {
                channel.enable_compression();
            }
            for request in requests {
                channel.write(request).unwrap();
                channel.flush().unwrap();
            }
            drop(channel);
            server.verify();
        }
    }

    #[test]
    fn a_dead_channel_gives_no_bytes_even_if_some_were_buffered() {
        let server = FakeServer::new(vec![Step::Send(vec![1; 12])]);
        let mut channel = channel(&server, false);
        assert_eq!(channel.view(4).unwrap(), &[1; 4]);
        channel.mark_failed();
        assert!(channel.view(4).is_err());
        assert!(channel.view(0).is_err());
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
