// MIT License
//
// Copyright (c) 2021 Hajime Nakagami<nakagami@gmail.com>
// Copyright (c) 2026 Roberto (wire compression implementation)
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

//! Wire Compression for Firebird protocol
//!
//! This module provides zlib-based compression for the Firebird wire protocol.
//! Compression is negotiated during the connection handshake and, if enabled,
//! all subsequent packets are compressed using zlib deflate/inflate.

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use super::error::Error;

/// Wire compressor using zlib (deflate/inflate)
///
/// Firebird wire compression uses raw zlib streams with a shared dictionary
/// that persists across packets. Each packet is compressed incrementally
/// and ends with a Z_SYNC_FLUSH marker.
pub struct WireCompressor {
    encoder: Compress,
    decoder: Decompress,
}

fn corrupt() -> Error {
    Error::IoError(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "corrupt deflate stream",
    ))
}

impl WireCompressor {
    /// Create a new wire compressor with default compression level
    pub fn new() -> Self {
        Self {
            encoder: Compress::new(Compression::default(), true),
            decoder: Decompress::new(true),
        }
    }

    /// Comprime `data` no fim de `out`, terminando num ponto de sincronismo (o outro lado consegue
    /// descomprimir tudo o que saiu). O estado continua de um pedido para o outro, como no Firebird.
    pub fn compress_into(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        let mut done = 0;
        loop {
            out.reserve((data.len() - done) / 2 + 256);
            let before = self.encoder.total_in();
            self.encoder
                .compress_vec(&data[done..], out, FlushCompress::Sync)
                .map_err(|_| corrupt())?;
            done += (self.encoder.total_in() - before) as usize;
            // Sobrou lugar na saida: nao ha nada retido no compressor.
            if done == data.len() && out.len() < out.capacity() {
                return Ok(());
            }
        }
    }

    /// Descomprime um pedaco do fluxo direto em `out` (ja alocado) e devolve quantos bytes de `data`
    /// usou e quantos escreveu. Escreveu menos do que cabia = nada ficou retido.
    pub fn decompress_slice(&mut self, data: &[u8], out: &mut [u8]) -> Result<(usize, usize), Error> {
        let (used, made) = (self.decoder.total_in(), self.decoder.total_out());
        let status = self
            .decoder
            .decompress(data, out, FlushDecompress::Sync)
            .map_err(|_| corrupt())?;
        // O fluxo do Firebird so acaba com a conexao: fim no meio dela e corrupcao.
        if matches!(status, Status::StreamEnd) {
            return Err(corrupt());
        }
        let used = (self.decoder.total_in() - used) as usize;
        let made = (self.decoder.total_out() - made) as usize;
        if used == 0 && made == 0 && !data.is_empty() && !out.is_empty() {
            return Err(corrupt());
        }
        Ok((used, made))
    }
}

impl Default for WireCompressor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress(compressor: &mut WireCompressor, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        compressor.compress_into(data, &mut out).unwrap();
        out
    }

    /// Descomprime tudo com uma saida de 1000 bytes por vez.
    fn decompress(decompressor: &mut WireCompressor, mut data: &[u8]) -> Result<Vec<u8>, Error> {
        let mut all = Vec::new();
        loop {
            let mut out = [0u8; 1000];
            let (used, made) = decompressor.decompress_slice(data, &mut out)?;
            all.extend_from_slice(&out[..made]);
            data = &data[used..];
            if data.is_empty() && made < out.len() {
                return Ok(all);
            }
        }
    }

    #[test]
    fn test_compress_decompress() {
        let mut compressor = WireCompressor::new();
        let original = b"Hello, World! This is a test of wire compression for Firebird.";
        let compressed = compress(&mut compressor, original);

        // Create a new compressor for decompression test
        let mut decompressor = WireCompressor::new();
        assert_eq!(original.as_slice(), decompress(&mut decompressor, &compressed).unwrap());
    }

    /// Blocos comprimidos cortados em qualquer ponto e saida bem maior que a entrada.
    #[test]
    fn a_stream_split_anywhere_decompresses_in_order() {
        let blocks: [Vec<u8>; 4] = [b"abc".to_vec(), vec![7u8; 300_000], Vec::new(), (0..5000u32).map(|i| (i * i) as u8).collect()];
        let mut compressor = WireCompressor::new();
        let mut wire = Vec::new();
        for block in &blocks {
            compressor.compress_into(block, &mut wire).unwrap();
        }
        assert!(wire.len() < 20_000);
        for piece in [1, 7, 1000, wire.len()] {
            let mut decompressor = WireCompressor::new();
            let mut out = Vec::new();
            for part in wire.chunks(piece) {
                out.extend(decompress(&mut decompressor, part).unwrap());
            }
            assert!(out == blocks.concat(), "pedacos de {piece}");
        }
        assert!(decompress(&mut WireCompressor::new(), b"isto nao e zlib").is_err());
    }

    #[test]
    fn test_compress_large_data() {
        let mut compressor = WireCompressor::new();

        // Create large repetitive data (compresses well)
        let original: Vec<u8> = (0..10000).map(|i| (i % 256) as u8).collect();

        let compressed = compress(&mut compressor, &original);

        // Repetitive data should compress significantly
        assert!(compressed.len() < original.len());

        // Verify decompression
        let mut decompressor = WireCompressor::new();
        let decompressed = decompress(&mut decompressor, &compressed).unwrap();

        assert_eq!(original, decompressed);
    }
}
