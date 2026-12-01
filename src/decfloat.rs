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
use rust_decimal::Decimal;

use super::*;

use super::error::ValueError;

fn dpd_bit_to_int(dpd: u16, mask: u16) -> u16 {
    if (dpd & mask) != 0 { 1 } else { 0 }
}

fn dpd_to_int(dpd: u16) -> Result<u16, ValueError> {
    // Convert DPD encodined value to int (0-999)
    // dpd: DPD encoded value. 10bit unsigned int

    let mut b: [u16; 10] = Default::default();

    b[9] = dpd_bit_to_int(dpd, 0x0200);
    b[8] = dpd_bit_to_int(dpd, 0x0100);
    b[7] = dpd_bit_to_int(dpd, 0x0080);
    b[6] = dpd_bit_to_int(dpd, 0x0040);
    b[5] = dpd_bit_to_int(dpd, 0x0020);
    b[4] = dpd_bit_to_int(dpd, 0x0010);
    b[3] = dpd_bit_to_int(dpd, 0x0008);
    b[2] = dpd_bit_to_int(dpd, 0x0004);
    b[1] = dpd_bit_to_int(dpd, 0x0002);
    b[0] = dpd_bit_to_int(dpd, 0x0001);

    let mut d: [u16; 3] = Default::default();

    if b[3] == 0 {
        d[2] = b[9] * 4 + b[8] * 2 + b[7];
        d[1] = b[6] * 4 + b[5] * 2 + b[4];
        d[0] = b[2] * 4 + b[1] * 2 + b[0];
    } else if b[3] == 1 && b[2] == 0 && b[1] == 0 {
        d[2] = b[9] * 4 + b[8] * 2 + b[7];
        d[1] = b[6] * 4 + b[5] * 2 + b[4];
        d[0] = 8 + b[0];
    } else if b[3] == 1 && b[2] == 0 && b[1] == 1 {
        d[2] = b[9] * 4 + b[8] * 2 + b[7];
        d[1] = 8 + b[4];
        d[0] = b[6] * 4 + b[5] * 2 + b[0];
    } else if b[3] == 1 && b[2] == 1 && b[1] == 0 {
        d[2] = 8 + b[7];
        d[1] = b[6] * 4 + b[5] * 2 + b[4];
        d[0] = b[9] * 4 + b[8] * 2 + b[0];
    } else if b[6] == 0 && b[5] == 0 && b[3] == 1 && b[2] == 1 && b[1] == 1 {
        d[2] = 8 + b[7];
        d[1] = 8 + b[4];
        d[0] = b[9] * 4 + b[8] * 2 + b[0];
    } else if b[6] == 0 && b[5] == 1 && b[3] == 1 && b[2] == 1 && b[1] == 1 {
        d[2] = 8 + b[7];
        d[1] = b[9] * 4 + b[8] * 2 + b[4];
        d[0] = 8 + b[0];
    } else if b[6] == 1 && b[5] == 0 && b[3] == 1 && b[2] == 1 && b[1] == 1 {
        d[2] = b[9] * 4 + b[8] * 2 + b[7];
        d[1] = 8 + b[4];
        d[0] = 8 + b[0];
    } else if b[6] == 1 && b[5] == 1 && b[3] == 1 && b[2] == 1 && b[1] == 1 {
        d[2] = 8 + b[7];
        d[1] = 8 + b[4];
        d[0] = 8 + b[0];
    } else {
        return Err(ValueError::new("can't decode decimal"));
    }

    Ok(d[2] * 100 + d[1] * 10 + d[0])
}

fn calc_significand(prefix: u64, dpd_bits_arg: u128, num_bits: u32) -> Result<u128, ValueError> {
    // prefix: digito mais significativo (vem do campo de combinacao)
    // dpd_bits: bits DPD (declets de 10 bits); num_bits: 50 (decimal64) ou 110 (decimal128)
    // https://en.wikipedia.org/wiki/Decimal128_floating-point_format#Densely_packed_decimal_significand_field
    let mut dpd_bits = dpd_bits_arg;
    let num_segments = num_bits / 10;
    let mut segments: Vec<u16> = Vec::new();
    for _ in 0..num_segments {
        segments.push(dpd_bits as u16 & 0b1111111111);
        dpd_bits >>= 10;
    }
    segments.reverse();

    let mut v = prefix as u128;
    for dpd in segments {
        v = v * 1000 + dpd_to_int(dpd)? as u128;
    }
    Ok(v)
}

const MAX_96_BITS: u128 = (1u128 << 96) - 1;
const OUT_OF_RANGE: &str = "valor decimal fora da faixa do Decimal (96 bits, escala ate 28)";

/// `digits * 10^exponent` como `Decimal`, com sinal. O `Decimal` guarda 96 bits de coeficiente e
/// escala 0..=28: o que nao cabe e erro (nunca truncamento nem panic). Zeros a direita do
/// coeficiente sao descartados so para encaixar a escala em 28.
pub fn decimal_from_parts(negative: bool, digits: u128, exponent: i32) -> Result<Decimal, ValueError> {
    let range = || ValueError::new(OUT_OF_RANGE);
    let mut digits = digits;
    let mut scale: u32 = 0;
    if exponent >= 0 {
        if digits != 0 {
            for _ in 0..exponent {
                digits = digits.checked_mul(10).filter(|d| *d <= MAX_96_BITS).ok_or_else(range)?;
            }
        }
    } else {
        scale = exponent.unsigned_abs();
        if digits == 0 {
            scale = scale.min(28);
        }
        while scale > 28 && digits % 10 == 0 {
            digits /= 10;
            scale -= 1;
        }
    }
    if digits > MAX_96_BITS || scale > 28 {
        return Err(range());
    }
    let n = digits as i128;
    Ok(Decimal::from_i128_with_scale(if negative { -n } else { n }, scale))
}

/// Inteiro com escala do Firebird (NUMERIC/DECIMAL): `value * 10^sqlscale` (a escala vem negativa).
pub fn decimal_from_scaled(value: i128, sqlscale: i32) -> Result<Decimal, ValueError> {
    decimal_from_parts(value < 0, value.unsigned_abs(), sqlscale)
}

fn decimal128_to_sign_digits_exponent(b: &[u8]) -> Result<(bool, u128, i32), ValueError> {
    // https://en.wikipedia.org/wiki/Decimal128_floating-point_format
    // O Firebird manda os 16 bytes em BIG-ENDIAN (confirmado no servidor: driver Go, p5).
    let b: [u8; 16] = b
        .try_into()
        .map_err(|_| ValueError::new("DECFLOAT(34) deve ter 16 bytes"))?;
    let negative = (b[0] & 0x80) == 0x80;

    let cf = (((b[0] & 0x7f) as u32) << 10) + ((b[1] as u32) << 2) + (b[2] >> 6) as u32;
    if (cf & 0x1F000) == 0x1F000 {
        return Err(ValueError::new(if negative { "-NaN" } else { "NaN" }));
    }
    if (cf & 0x1F000) == 0x1E000 {
        return Err(ValueError::new(if negative { "-Inf" } else { "Inf" }));
    }

    let (mut exponent, prefix): (i32, u64) = if (cf & 0x18000) == 0x00000 {
        ((cf & 0x00fff) as i32, ((cf >> 12) & 0x07) as u64)
    } else if (cf & 0x18000) == 0x08000 {
        (0x1000 + (cf & 0x00fff) as i32, ((cf >> 12) & 0x07) as u64)
    } else if (cf & 0x18000) == 0x10000 {
        (0x2000 + (cf & 0x00fff) as i32, ((cf >> 12) & 0x07) as u64)
    } else if (cf & 0x1e000) == 0x18000 {
        ((cf & 0x00fff) as i32, 8 + ((cf >> 12) & 0x01) as u64)
    } else if (cf & 0x1e000) == 0x1a000 {
        (0x1000 + (cf & 0x00fff) as i32, 8 + ((cf >> 12) & 0x01) as u64)
    } else if (cf & 0x1e000) == 0x1c000 {
        (0x2000 + (cf & 0x00fff) as i32, 8 + ((cf >> 12) & 0x01) as u64)
    } else {
        return Err(ValueError::new("decimal128 value error"));
    };
    exponent -= 6176;

    let mask: u128 = (1u128 << 110) - 1;
    let digits = calc_significand(prefix, u128::from_be_bytes(b) & mask, 110)?;
    Ok((negative, digits, exponent))
}

/// DEC_FIXED (obsoleto): 16 bytes big-endian em complemento de dois, com a escala do describe.
pub fn decimal_fixed_to_decimal(b: &[u8], scale: i32) -> Result<Decimal, ValueError> {
    let b: [u8; 16] = b
        .try_into()
        .map_err(|_| ValueError::new("NUMERIC(38) deve ter 16 bytes"))?;
    decimal_from_scaled(i128::from_be_bytes(b), scale)
}

pub fn decimal64_to_decimal(b: &[u8]) -> Result<Decimal, ValueError> {
    // https://en.wikipedia.org/wiki/Decimal64_floating-point_format
    let b: [u8; 8] = b
        .try_into()
        .map_err(|_| ValueError::new("DECFLOAT(16) deve ter 8 bytes"))?;
    let negative = (b[0] & 0x80) == 0x80;
    let cf = ((b[0] as u32) >> 2) & 0x1f;

    if cf == 0x1f {
        return Err(ValueError::new(if negative { "-NaN" } else { "NaN" }));
    }
    if cf == 0x1e {
        return Err(ValueError::new(if negative { "-Inf" } else { "Inf" }));
    }

    let exponent: i32 = (((b[0] as i32) & 3) << 6) + (((b[1] as i32) >> 2) & 0x3f);
    // Em Rust `+` precede `&`: o prefixo e `8 + (cf & 1)`, escrito com parenteses.
    let (exponent, prefix): (i32, u64) = if (cf & 0x18) == 0x00 {
        (exponent, (cf & 0x07) as u64)
    } else if (cf & 0x18) == 0x08 {
        (0x100 + exponent, (cf & 0x07) as u64)
    } else if (cf & 0x18) == 0x10 {
        (0x200 + exponent, (cf & 0x07) as u64)
    } else if (cf & 0x1e) == 0x18 {
        (exponent, 8 + (cf & 1) as u64)
    } else if (cf & 0x1e) == 0x1a {
        (0x100 + exponent, 8 + (cf & 1) as u64)
    } else if (cf & 0x1e) == 0x1c {
        (0x200 + exponent, 8 + (cf & 1) as u64)
    } else {
        return Err(ValueError::new("decimal64 value error"));
    };

    let mask: u128 = (1u128 << 50) - 1;
    let digits = calc_significand(prefix, u64::from_be_bytes(b) as u128 & mask, 50)?;
    decimal_from_parts(negative, digits, exponent - 398)
}

pub fn decimal128_to_decimal(b: &[u8]) -> Result<Decimal, ValueError> {
    let (negative, digits, exponent) = decimal128_to_sign_digits_exponent(b)?;
    decimal_from_parts(negative, digits, exponent)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// decimal128 big-endian com coeficiente de um digito (0-9) e expoente `exp` (mesma forma do
    /// repro do driver Go, medido no servidor): sinal | combinacao | 110 bits DPD.
    fn decimal128_de(negative: bool, digit: u8, exp: i32) -> [u8; 16] {
        let biased = (exp + 6176) as u32; // 14 bits
        let cf = ((biased >> 12) << 15) | (biased & 0xfff);
        let mut b = [0u8; 16];
        b[0] = (cf >> 10) as u8;
        b[1] = (cf >> 2) as u8;
        b[2] = ((cf & 3) as u8) << 6;
        b[15] = digit;
        if negative {
            b[0] |= 0x80;
        }
        b
    }

    fn decimal64_de(negative: bool, digit: u8, exp: i32) -> [u8; 8] {
        let biased = (exp + 398) as u32; // 10 bits
        let cf = (biased >> 8) << 3; // 2 bits altos do expoente | digito mais significativo 0
        let low = biased & 0xff;
        let mut b = [0u8; 8];
        b[0] = ((cf << 2) as u8) | ((low >> 6) as u8);
        b[1] = ((low & 0x3f) << 2) as u8;
        b[7] = digit;
        if negative {
            b[0] |= 0x80;
        }
        b
    }

    #[test]
    fn decimal128_decodes_big_endian_with_the_full_exponent() {
        for exp in [0, 1, -1, 10, -10, -28, 20] {
            for negative in [false, true] {
                let got = decimal128_to_decimal(&decimal128_de(negative, 7, exp)).unwrap();
                let mut want = Decimal::from(7);
                if exp >= 0 {
                    want *= Decimal::from(10u128.pow(exp as u32));
                } else {
                    want = Decimal::new(7, (-exp) as u32);
                }
                if negative {
                    want = -want;
                }
                assert_eq!(got, want, "exp={exp} negative={negative}");
            }
        }
        // 750 -> declet DPD 0x3D0; -7.50 = coeficiente 750, expoente -2 (valor da Wikipedia)
        let mut b = decimal128_de(true, 0, -2);
        b[14] = 0x03;
        b[15] = 0xD0;
        assert_eq!(decimal128_to_decimal(&b).unwrap().to_string(), "-7.50");
    }

    #[test]
    fn decimal64_decodes_big_endian_and_the_prefix_precedence_is_right() {
        for exp in [0, 1, -1, 5, -5, -28] {
            let got = decimal64_to_decimal(&decimal64_de(false, 9, exp)).unwrap();
            let want = if exp >= 0 {
                Decimal::from(9u64 * 10u64.pow(exp as u32))
            } else {
                Decimal::new(9, (-exp) as u32)
            };
            assert_eq!(got, want, "exp={exp}");
        }
        assert_eq!(decimal64_to_decimal(&decimal64_de(true, 1, 0)).unwrap(), Decimal::from(-1));
        // coeficiente com digito mais significativo >= 8 (campo de combinacao 11xxx): 8xxxxxxxxxxxxxxx
        // 9000000000000000 = prefixo 9 + 15 zeros (declets 000)
        let mut b = [0u8; 8];
        let biased = 398u32; // expoente 0: bits altos 01 (0x1a no campo de combinacao), baixos 0x8E
        let cf = 0b11011; // 11 | 01 | bit baixo do digito (9 = 1001)
        b[0] = ((cf << 2) as u8) | (((biased >> 6) & 3) as u8);
        b[1] = ((biased & 0x3f) << 2) as u8;
        assert_eq!(decimal64_to_decimal(&b).unwrap().to_string(), "9000000000000000");
    }

    #[test]
    fn decfloat_wrong_sizes_special_values_and_huge_values_are_errors_not_panics() {
        assert!(decimal64_to_decimal(&[0u8; 16]).is_err());
        assert!(decimal64_to_decimal(&[0u8; 7]).is_err());
        assert!(decimal128_to_decimal(&[0u8; 8]).is_err());
        assert!(decimal_fixed_to_decimal(&[0u8; 8], -2).is_err());
        // NaN e Inf
        let mut nan = [0u8; 16];
        nan[0] = 0x7c;
        assert_eq!(decimal128_to_decimal(&nan).unwrap_err().message, "NaN");
        let mut inf = [0u8; 8];
        inf[0] = 0x78;
        assert!(decimal64_to_decimal(&inf).is_err());
        // expoente que nao cabe no Decimal: erro, nao panic nem escala gigante
        assert!(decimal128_to_decimal(&decimal128_de(false, 7, 6000)).is_err());
        assert!(decimal128_to_decimal(&decimal128_de(false, 7, -6176)).is_err());
        assert!(decimal128_to_decimal(&decimal128_de(false, 7, -100)).is_err());
        // coeficiente grande demais (34 digitos de 9) nao e cortado para i64
        assert!(decimal_from_parts(false, 10u128.pow(33), 0).is_err());
    }

    #[test]
    fn decimal_from_parts_keeps_the_whole_coefficient_and_the_sign() {
        assert_eq!(decimal_from_parts(false, MAX_96_BITS, 0).unwrap().to_string(), "79228162514264337593543950335");
        assert!(decimal_from_parts(false, MAX_96_BITS + 1, 0).is_err());
        assert_eq!(decimal_from_parts(true, 5, 3).unwrap(), Decimal::from(-5000));
        assert_eq!(decimal_from_parts(false, 12345, -2).unwrap().to_string(), "123.45");
        // escala acima de 28: zeros a direita do coeficiente encaixam, o resto e erro
        assert_eq!(decimal_from_parts(false, 10u128.pow(10), -30).unwrap().scale(), 28);
        assert!(decimal_from_parts(false, 7, -30).is_err());
        assert_eq!(decimal_from_parts(false, 0, -400).unwrap(), Decimal::ZERO);
    }

    #[test]
    fn numeric_with_scale_uses_all_sixteen_bytes_and_power_of_ten_for_positive_scale() {
        assert_eq!(decimal_from_scaled(12345, -2).unwrap().to_string(), "123.45");
        assert_eq!(decimal_from_scaled(-5, 0).unwrap(), Decimal::from(-5));
        // escala POSITIVA multiplica por 10^escala (antes multiplicava pela propria escala)
        assert_eq!(decimal_from_scaled(7, 3).unwrap(), Decimal::from(7000));
        // NUMERIC(38) acima de 96 bits: erro, nao valor truncado
        assert!(decimal_from_scaled(i128::MAX, -2).is_err());
        // DEC_FIXED big-endian de 16 bytes
        let mut b = [0u8; 16];
        b[14] = 0x27;
        b[15] = 0x10; // 10000
        assert_eq!(decimal_fixed_to_decimal(&b, -2).unwrap().to_string(), "100.00");
        let neg = (-300i128).to_be_bytes();
        assert_eq!(decimal_fixed_to_decimal(&neg, 0).unwrap(), Decimal::from(-300));
    }
}
