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

// See http://srp.stanford.edu/design.html

#![allow(dead_code)]

use std::io::prelude::*;

use digest::Digest;
use sha1::Sha1;
use sha2::Sha256;
use num_bigint::BigInt;
use rand::prelude::*;

use super::*;

const SRP_KEY_SIZE: usize = 128;
const SRP_SALT_SIZE: usize = 32;

// Debug constants - only available in test builds
#[cfg(test)]
const DEBUG_PRIVATE_KEY: &'static [u8; 64] =
    b"60975527035CF2AD1989806F0407210BC81EDC04E2762A56AFD529DDDA2D4393";
#[cfg(test)]
const DEBUG_SALT: &str = "02E268803000000079A478A700000002D1A6979000000026E1601C000000054F";

fn pad(v: &BigInt) -> Vec<u8> {
    let mut buf: Vec<u8> = utils::big_int_to_bytes(v);
    while buf.len() > SRP_KEY_SIZE {
        buf.remove(0);
    }
    buf
}

fn get_prime() -> (BigInt, BigInt, BigInt) {
    let prime: BigInt = utils::big_int_from_hex_string(b"E67D2E994B2F900C3F41F08F5BB2627ED0D49EE1FE767A52EFCD565CD6E768812C3E1E9CE8F0A8BEA6CB13CD29DDEBF7A96D4A93B55D488DF099A15C89DCB0640738EB2CBDD9A8F7BAB561AB1B0DC1C6CDABF303264A08D1BCA932D1F1EE428B619D970F342ABA9A65793B8B2F041AE5364350C16F735F56ECBCA87BD57B29E7");
    let g: BigInt = utils::big_int_from_string(b"2");
    let k: BigInt =
        utils::big_int_from_string(b"1277432915985975349439481660349303019122249719989");
    (prime, g, k)
}

/// Chave publica do servidor aceitavel: B % N != 0 (senao o segredo de sessao e zero e o
/// protocolo SRP exige recusar).
pub fn valid_server_public(key_public_b: &BigInt) -> bool {
    let (prime, _, _) = get_prime();
    // 0 < B < N (tambem recusa B maior que N, que `pad` truncaria em silencio).
    key_public_b > &BigInt::from(0u32) && key_public_b < &prime
}

pub fn get_scramble(key_public_a: &BigInt, key_public_b: &BigInt) -> BigInt {
    // key_a:A client public ephemeral values
    // key_b:B server public ephemeral values
    let mut hasher = Sha1::new();
    hasher.update(&pad(key_public_a));
    hasher.update(&pad(key_public_b));
    utils::big_int_from_hex_string(hex::encode(hasher.finalize()).as_bytes())
}

pub fn get_string_hash(s: &str) -> BigInt {
    let mut hasher = Sha1::new();
    hasher.update(s.as_bytes());
    utils::big_int_from_hex_string(hex::encode(hasher.finalize()).as_bytes())
}

pub fn get_user_hash(salt: &[u8], user: &str, password: &str) -> BigInt {
    let mut hash1 = Sha1::new();
    hash1.update(user.as_bytes());
    hash1.update(b":");
    hash1.update(password.as_bytes());
    let hash1_result = hash1.finalize();
    let mut hash2 = Sha1::new();
    hash2.update(salt);
    hash2.update(&hash1_result);
    utils::bytes_to_big_int(&hash2.finalize())
}

pub fn get_client_seed() -> (BigInt, BigInt) {
    let (prime, g, _) = get_prime();
    let r: u128 = random();
    let key_private_a = BigInt::from(r);

    let key_public_a = g.modpow(&key_private_a, &prime);
    (key_public_a, key_private_a)
}

pub fn get_salt() -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    for _ in 0..SRP_SALT_SIZE {
        buf.push(random());
    }
    assert!(buf.len() == SRP_SALT_SIZE);
    buf
}

pub fn get_verifier(user: &str, password: &str, salt: &Vec<u8>) -> BigInt {
    let (prime, g, _k) = get_prime();
    let x = get_user_hash(salt, user, password);
    g.modpow(&x, &prime)
}

pub fn get_server_seed(v: &BigInt) -> (BigInt, BigInt) {
    let (prime, g, k) = get_prime();
    let r: u128 = random();
    let key_private_b = BigInt::from(r);

    let gb = g.modpow(&key_private_b, &prime); // gb = pow(g, b, N)
    let kv = (&k * v) % &prime; // kv = (k * v) % N
    let key_public_b = (&kv + &gb) % &prime; // B = (kv + gb) % N

    (key_public_b, key_private_b) // (B, b)
}

pub fn get_client_session(
    user: &str,
    password: &str,
    salt: &[u8],
    key_public_a: &BigInt,
    key_public_b: &BigInt,
    key_private_a: &BigInt,
) -> Result<Vec<u8>, &'static str> {
    let (prime, g, k) = get_prime();
    let u = get_scramble(key_public_a, key_public_b);
    let x = get_user_hash(salt, user, password);
    let gx = g.modpow(&x, &prime);
    let kgx = (&k * &gx) % &prime;
    let diff = (key_public_b - kgx) % &prime;
    // B == k*g^x (mod N) daria segredo de sessao zero: servidor invalido ou hostil, nao panic.
    if diff.sign() == num_bigint::Sign::NoSign {
        return Err("chave publica do servidor invalida (B igual a k*g^x)");
    }
    let ux = (u * x) % &prime;
    let aux = (key_private_a + ux) % &prime;
    let session_secret = diff.modpow(&aux, &prime);
    if session_secret.sign() != num_bigint::Sign::Plus {
        return Err("segredo de sessao SRP invalido");
    }
    Ok(utils::big_int_to_sha1(&session_secret))
}

pub fn get_server_session(
    user: &str,
    password: &str,
    salt: &Vec<u8>,
    key_public_a: &BigInt,
    key_public_b: &BigInt,
    key_private_b: &BigInt,
) -> Vec<u8> {
    let (prime, _, _) = get_prime();
    let u = get_scramble(key_public_a, key_public_b);
    let v = get_verifier(user, password, salt);
    let vu = v.modpow(&u, &prime);
    let avu = (key_public_a * vu) % &prime;
    let session_secret = avu.modpow(&key_private_b, &prime);
    utils::big_int_to_sha1(&session_secret)
}

pub fn get_client_proof(
    user: &str,
    password: &str,
    salt: &[u8],
    key_public_a: &BigInt,
    key_public_b: &BigInt,
    key_private_a: &BigInt,
    plugin_name: &str,
) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    // M = H(H(N) xor H(g), H(I), s, A, B, K)

    let (prime, g, _) = get_prime();
    let key_k = get_client_session(
        user,
        password,
        salt,
        key_public_a,
        key_public_b,
        key_private_a,
    )?;
    let n1 = utils::bytes_to_big_int(&utils::big_int_to_sha1(&prime));
    let n2 = utils::bytes_to_big_int(&utils::big_int_to_sha1(&g));
    let n3 = n1.modpow(&n2, &prime);
    let n4 = get_string_hash(user);

    let key_m: Vec<u8>;
    // Srp
    if plugin_name == "Srp" {
        let mut hasher = Sha1::new();
        hasher.update(&utils::big_int_to_bytes(&n3));
        hasher.update(&utils::big_int_to_bytes(&n4));
        hasher.update(salt);
        hasher.update(&utils::big_int_to_bytes(&key_public_a));
        hasher.update(&utils::big_int_to_bytes(&key_public_b));
        hasher.update(&key_k);
        key_m = hasher.finalize().to_vec();
    } else if plugin_name == "Srp256" {
        let mut hasher = Sha256::new();
        hasher.update(&utils::big_int_to_bytes(&n3));
        hasher.update(&utils::big_int_to_bytes(&n4));
        hasher.update(salt);
        hasher.update(&utils::big_int_to_bytes(&key_public_a));
        hasher.update(&utils::big_int_to_bytes(&key_public_b));
        hasher.update(&key_k);
        key_m = hasher.finalize().to_vec();
    } else {
        return Err("plugin de autenticacao SRP desconhecido");
    }

    Ok((key_m, key_k)) // M, K
}

pub fn get_srp_client_public_bytes(client_public: &BigInt) -> Vec<u8> {
    let mut v: Vec<u8> = Vec::new();

    let hex_string = hex::encode(&utils::big_int_to_bytes(client_public));
    let b = &hex_string.as_bytes();
    if b.len() > 254 {
        v.push(CNCT_SPECIFIC_DATA);
        v.push(255);
        v.push(0);
        v.write(&b[..254]).unwrap();

        v.push(CNCT_SPECIFIC_DATA);
        v.push((b.len() - 254 + 1) as u8);
        v.push(1);
        v.write(&b[254..]).unwrap();
    } else {
        v.push(CNCT_SPECIFIC_DATA);
        v.push(b.len() as u8 + 1);
        v.push(0);
        v.write(&b).unwrap();
    }
    v
}

#[test]
fn test_srp() {
    let user = "SYSDBA";
    let password = "masterkey";

    // Client send A to Server
    let (key_public_a, key_private_a) = get_client_seed();

    // Server send B, salt to Client
    let salt = get_salt();
    let v = get_verifier(&user, &password, &salt);
    let (key_public_b, key_private_b) = get_server_seed(&v);

    let server_key = get_server_session(
        &user,
        &password,
        &salt,
        &key_public_a,
        &key_public_b,
        &key_private_b,
    );

    let (_, client_key) = get_client_proof(
        &user,
        &password,
        &salt,
        &key_public_a,
        &key_public_b,
        &key_private_a,
        "Srp",
    )
    .unwrap();
    assert_eq!(&server_key, &client_key);

    let (_, client_key) = get_client_proof(
        &user,
        &password,
        &salt,
        &key_public_a,
        &key_public_b,
        &key_private_a,
        "Srp256",
    )
    .unwrap();
    assert_eq!(&server_key, &client_key);
}

/// Regressao: `(B - k*g^x) % N` com B < k*g^x (cerca de metade das conexoes) fica negativo
/// com o `%` de resto com sinal, e com expoente `a + u*x` impar o `modpow` poderia sair
/// negativo (panic em `big_int_to_bytes`). `modpow` do num-bigint 0.2.6 normaliza pelo sinal
/// do modulo; este teste fixa o caso B < kgx e expoente impar e compara com a conta
/// normalizada a mao (diff + N).
#[test]
fn test_client_session_with_b_below_kgx_and_odd_exponent() {
    let (prime, g, k) = get_prime();
    let (user, password) = ("SYSDBA", "masterkey");
    let salt = [7u8; 32];
    let x = get_user_hash(&salt, user, password);
    let kgx = (&k * g.modpow(&x, &prime)) % &prime;
    let key_public_b = &kgx - BigInt::from(12345u32);
    assert!(key_public_b.sign() == num_bigint::Sign::Plus && key_public_b < kgx);
    let key_public_a = g.modpow(&BigInt::from(99u32), &prime);
    let u = get_scramble(&key_public_a, &key_public_b);
    let ux = (&u * &x) % &prime;
    // Escolhe o segredo privado de A para que o expoente seja impar.
    let mut key_private_a = BigInt::from(1u32);
    let aux = loop {
        let aux = (&key_private_a + &ux) % &prime;
        if aux.to_bytes_be().1.last().is_some_and(|b| b % 2 == 1) {
            break aux;
        }
        key_private_a += 1;
    };
    // Conta de referencia com a diferenca levada para [0, N).
    let diff = ((&key_public_b - &kgx) % &prime + &prime) % &prime;
    let expected = utils::big_int_to_sha1(&diff.modpow(&aux, &prime));
    let key = get_client_session(
        user,
        password,
        &salt,
        &key_public_a,
        &key_public_b,
        &key_private_a,
    )
    .unwrap();
    assert_eq!(key, expected);
}

/// Servidor que manda B == k*g^x (mod N), dentro de (0, N): a diferenca e zero e o segredo de
/// sessao tambem; deve ser recusa de autenticacao, nunca panic. Plugin desconhecido idem.
#[test]
fn test_server_public_equal_to_kgx_and_unknown_plugin_are_errors_not_panics() {
    let (prime, g, k) = get_prime();
    let (user, password) = ("SYSDBA", "masterkey");
    let salt = [7u8; 32];
    let x = get_user_hash(&salt, user, password);
    let kgx = (&k * g.modpow(&x, &prime)) % &prime;
    assert!(valid_server_public(&kgx));
    let (a_pub, a_priv) = get_client_seed();
    assert!(get_client_session(user, password, &salt, &a_pub, &kgx, &a_priv).is_err());
    for plugin in ["Srp", "Srp256"] {
        assert!(get_client_proof(user, password, &salt, &a_pub, &kgx, &a_priv, plugin).is_err());
    }
    let (b_pub, _) = get_server_seed(&get_verifier(user, password, &salt.to_vec()));
    assert!(get_client_proof(user, password, &salt, &a_pub, &b_pub, &a_priv, "Outro").is_err());
    // zero e negativo nao derrubam a conversao
    assert_eq!(utils::big_int_to_bytes(&BigInt::from(0u32)), vec![0u8]);
    let _ = utils::big_int_to_bytes(&BigInt::from(-5i32));
}

/// Cliente e servidor chegam ao mesmo segredo em muitas rodadas aleatorias (o
/// `test_srp` acima roda uma so e passaria por sorte na metade das vezes).
#[test]
fn test_srp_many_random_rounds() {
    for _ in 0..200 {
        let salt = get_salt();
        let v = get_verifier("SYSDBA", "masterkey", &salt);
        let (a_pub, a_priv) = get_client_seed();
        let (b_pub, b_priv) = get_server_seed(&v);
        let server = get_server_session("SYSDBA", "masterkey", &salt, &a_pub, &b_pub, &b_priv);
        let (_, client) = get_client_proof(
            "SYSDBA",
            "masterkey",
            &salt,
            &a_pub,
            &b_pub,
            &a_priv,
            "Srp256",
        )
        .unwrap();
        assert_eq!(server, client);
    }
}

/// Item 19 (SRP-PAD): o scramble e SHA1(A || B) com os valores em bytes MINIMOS (sem zeros a
/// esquerda), como o Firebird (`getBytes`) e o driver Go (`pad` corta os zeros: srp.go:45-72).
/// Completar ate 128 bytes quebraria a autenticacao quando A ou B tem menos de 128 bytes.
#[test]
fn test_scramble_uses_minimal_bytes_like_firebird_and_go() {
    let a = BigInt::from(5u32);
    let b = BigInt::from(0x0102u32);
    assert_eq!(pad(&a), vec![5u8]);
    assert_eq!(pad(&b), vec![1u8, 2u8]);
    let mut hasher = Sha1::new();
    hasher.update([5u8]);
    hasher.update([1u8, 2u8]);
    let expected = utils::bytes_to_big_int(&hasher.finalize());
    assert_eq!(get_scramble(&a, &b), expected);
    // A com zeros a esquerda no tamanho de 128 bytes ainda e minimo
    let big = BigInt::from(1u32) << 1000usize;
    assert_eq!(pad(&big).len(), 126);
}

#[test]
fn test_server_public_must_be_between_zero_and_n() {
    let (prime, _, _) = get_prime();
    assert!(!valid_server_public(&BigInt::from(0u32)));
    assert!(!valid_server_public(&BigInt::from(-5)));
    assert!(!valid_server_public(&prime));
    assert!(!valid_server_public(&(&prime + 1)));
    assert!(valid_server_public(&BigInt::from(1u32)));
    assert!(valid_server_public(&(&prime - 1)));
}
