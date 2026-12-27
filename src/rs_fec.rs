//! Algebraic correction for the retained RS(32,24) parity checks.
//! Codeword position i uses the nonzero field point 2^(i+1) in GF(256), reduced by polynomial 0x11D. Check row j is the sum of byte[i] * point[i]^j for j from zero through seven. This matches chord's encoder exactly.
//! Berlekamp-Massey finds a recurrence for the syndrome sequence. Its locator polynomial is evaluated at each inverse codeword point to identify error positions. A bounded Vandermonde solve obtains error magnitudes, and all eight parity checks are verified after correction.
//! Hard decoding corrects up to four unknown erroneous bytes. If that fails, low-confidence positions are tried as erasures in increasing prefix lengths. Eliminating each erasure from the syndrome sequence leaves a shorter sequence for the unknown-error locator. Accepted patterns satisfy 2E + S <= 8.
//! Confidence chooses erasure hypotheses. A candidate outside the actual correction radius may be a different valid codeword. The caller must retain its packet or block CRC validation. Simulation also compares recovered data with the generated source.
//! Field arithmetic, locator storage and linear solves use fixed arrays. Decoding runs in bounded time on stack storage.

use crate::chord::{ChordError, RS_BLOCK_BYTES, RS_DATA_BYTES, RS_PARITY_BYTES};

const CHECKS: usize = RS_PARITY_BYTES;

struct Field {
    exp: [u8; 512],
    log: [u8; 256],
}

const fn field() -> Field {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut value = 1u16;
    let mut index = 0usize;

    while index < 255 {
        exp[index] = value as u8;
        log[value as usize] = index as u8;
        value <<= 1;
        if value & 0x100 != 0 {
            value ^= 0x11D;
        }
        index += 1;
    }
    while index < 512 {
        exp[index] = exp[index - 255];
        index += 1;
    }
    Field { exp, log }
}

const FIELD: Field = field();

#[inline]
fn mul(left: u8, right: u8) -> u8 {
    if left == 0 || right == 0 {
        0
    } else {
        FIELD.exp[FIELD.log[left as usize] as usize + FIELD.log[right as usize] as usize]
    }
}

#[inline]
fn div(left: u8, right: u8) -> u8 {
    assert!(right != 0, "finite field division by zero");
    if left == 0 {
        0
    } else {
        FIELD.exp[
            FIELD.log[left as usize] as usize + 255
                - FIELD.log[right as usize] as usize
        ]
    }
}

fn point(position: usize) -> u8 {
    FIELD.exp[position + 1]
}

fn syndromes(word: &[u8; RS_BLOCK_BYTES]) -> [u8; CHECKS] {
    let mut out = [0u8; CHECKS];
    for (position, &byte) in word.iter().enumerate() {
        let x = point(position);
        let mut power = 1u8;
        for syndrome in &mut out {
            *syndrome ^= mul(byte, power);
            power = mul(power, x);
        }
    }
    out
}

/// Locator coefficients use ascending powers: c[0] + c[1]z + ...
/// The syndrome sequence starts with check exponent zero. The recurrence calculation follows that exponent-zero convention.
fn locator(sequence: &[u8]) -> Option<([u8; CHECKS + 1], usize)> {
    let mut current = [0u8; CHECKS + 1];
    let mut previous = [0u8; CHECKS + 1];
    current[0] = 1;
    previous[0] = 1;

    let mut degree = 0usize;
    let mut distance = 1usize;
    let mut last_discrepancy = 1u8;

    for index in 0..sequence.len() {
        let mut discrepancy = sequence[index];
        for coefficient in 1..=degree {
            discrepancy ^= mul(current[coefficient], sequence[index - coefficient]);
        }
        if discrepancy == 0 {
            distance += 1;
            continue;
        }
        if distance > CHECKS {
            return None;
        }

        let saved = current;
        let scale = div(discrepancy, last_discrepancy);
        for coefficient in 0..=CHECKS - distance {
            current[coefficient + distance] ^= mul(scale, previous[coefficient]);
        }

        if 2 * degree <= index {
            degree = index + 1 - degree;
            previous = saved;
            last_discrepancy = discrepancy;
            distance = 1;
        } else {
            distance += 1;
        }
    }

    if degree * 2 > sequence.len() {
        None
    } else {
        Some((current, degree))
    }
}

fn evaluate(polynomial: &[u8; CHECKS + 1], degree: usize, x: u8) -> u8 {
    let mut value = polynomial[degree];
    for index in (0..degree).rev() {
        value = mul(value, x) ^ polynomial[index];
    }
    value
}

/// Solves the first position_count syndrome rows for correction magnitudes.
/// Distinct nonzero codeword points make this Vandermonde matrix invertible. Remaining syndrome rows verify the candidate.
fn magnitudes(
    syndrome: &[u8; CHECKS],
    positions: &[usize; CHECKS],
    count: usize,
) -> Option<[u8; CHECKS]> {
    if count == 0 || count > CHECKS {
        return None;
    }
    let mut matrix = [[0u8; CHECKS + 1]; CHECKS];

    for column in 0..count {
        let x = point(positions[column]);
        let mut power = 1u8;
        for row in 0..count {
            matrix[row][column] = power;
            power = mul(power, x);
        }
    }
    for row in 0..count {
        matrix[row][count] = syndrome[row];
    }

    for column in 0..count {
        let pivot = (column..count).find(|row| matrix[*row][column] != 0)?;
        matrix.swap(column, pivot);
        let inverse = div(1, matrix[column][column]);
        for entry in column..=count {
            matrix[column][entry] = mul(matrix[column][entry], inverse);
        }

        for row in 0..count {
            if row == column {
                continue;
            }
            let scale = matrix[row][column];
            if scale == 0 {
                continue;
            }
            for entry in column..=count {
                matrix[row][entry] ^= mul(scale, matrix[column][entry]);
            }
        }
    }

    let mut out = [0u8; CHECKS];
    for row in 0..count {
        out[row] = matrix[row][count];
    }
    Some(out)
}

fn attempt(
    word: &[u8; RS_BLOCK_BYTES],
    syndrome: &[u8; CHECKS],
    erased: &[usize],
) -> Option<([u8; RS_DATA_BYTES], usize)> {
    let mut reduced = *syndrome;
    let mut length = CHECKS;

    // S[j+1] + X*S[j] removes the contribution at the erased field point X. Unknown contributions retain a geometric sequence with rescaled weight.
    for &position in erased {
        let x = point(position);
        for index in 0..length - 1 {
            reduced[index] = reduced[index + 1] ^ mul(x, reduced[index]);
        }
        length -= 1;
    }

    let (polynomial, degree) = locator(&reduced[..length])?;
    if 2 * degree + erased.len() > CHECKS {
        return None;
    }

    let mut positions = [0usize; CHECKS];
    positions[..erased.len()].copy_from_slice(erased);
    let mut count = erased.len();
    let mut roots = 0usize;

    for position in 0..RS_BLOCK_BYTES {
        if erased.contains(&position) {
            continue;
        }
        if evaluate(&polynomial, degree, div(1, point(position))) == 0 {
            if count == CHECKS {
                return None;
            }
            positions[count] = position;
            count += 1;
            roots += 1;
        }
    }
    if roots != degree {
        return None;
    }

    let corrections = magnitudes(syndrome, &positions, count)?;
    let mut corrected = *word;
    let mut changed = 0usize;
    for index in 0..count {
        if corrections[index] != 0 {
            corrected[positions[index]] ^= corrections[index];
            changed += 1;
        }
    }
    if changed == 0 || syndromes(&corrected).iter().any(|value| *value != 0) {
        return None;
    }

    let mut data = [0u8; RS_DATA_BYTES];
    data.copy_from_slice(&corrected[..RS_DATA_BYTES]);
    Some((data, changed))
}

/// Corrects one codeword while retaining the caller's confidence convention.
/// Hard correction is attempted first. Erasure candidates have confidence below 0.40, matching the physical decoder's existing low-confidence threshold. Nonfinite confidence is treated as unreliable.
#[cfg(test)]
pub(crate) fn decode_rs_block(
    encoded: &[u8],
    confidence: &[f64],
) -> Result<([u8; RS_DATA_BYTES], usize), ChordError> {
    decode_rs_block_validated(encoded, confidence, &mut |_| true)
}

/// Continues erasure hypotheses until a corrected codeword passes validation.
/// The validator receives only corrected data. The Radio receiver uses its existing block CRC and header-count constraints. After a rejected hard-decoding candidate, confidence-selected erasure candidates are still considered.
pub(crate) fn decode_rs_block_validated(
    encoded: &[u8],
    confidence: &[f64],
    accepted: &mut impl FnMut(&[u8; RS_DATA_BYTES]) -> bool,
) -> Result<([u8; RS_DATA_BYTES], usize), ChordError> {
    if encoded.len() != RS_BLOCK_BYTES || confidence.len() != RS_BLOCK_BYTES {
        return Err(ChordError::Fec);
    }
    let mut word = [0u8; RS_BLOCK_BYTES];
    word.copy_from_slice(encoded);
    let syndrome = syndromes(&word);

    if syndrome.iter().all(|value| *value == 0) {
        let mut data = [0u8; RS_DATA_BYTES];
        data.copy_from_slice(&word[..RS_DATA_BYTES]);
        return if accepted(&data) {
            Ok((data, 0))
        } else {
            Err(ChordError::Fec)
        };
    }
    if let Some(decoded) = attempt(&word, &syndrome, &[]) {
        if accepted(&decoded.0) {
            return Ok(decoded);
        }
    }

    let mut order = [0usize; RS_BLOCK_BYTES];
    for (index, position) in order.iter_mut().enumerate() {
        *position = index;
    }
    let reliability = |position: usize| {
        if confidence[position].is_finite() {
            confidence[position]
        } else {
            0.0
        }
    };
    order.sort_by(|left, right| {
        reliability(*left).total_cmp(&reliability(*right))
            .then(left.cmp(right))
    });

    let candidates = order.iter()
        .take_while(|position| reliability(**position) < 0.40)
        .count().min(CHECKS);
    for erased in 1..=candidates {
        if let Some(decoded) = attempt(&word, &syndrome, &order[..erased]) {
            if accepted(&decoded.0) {
                return Ok(decoded);
            }
        }
    }
    Err(ChordError::Fec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_unknown_bytes_are_corrected_with_high_confidence() {
        let mut data = [0u8; RS_DATA_BYTES];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(29).wrapping_add(7);
        }
        let mut word = crate::chord::encode_rs_block(&data).unwrap();
        for (index, position) in [0, 9, 20, 31].into_iter().enumerate() {
            word[position] ^= 0x31 + index as u8;
        }

        let (decoded, changed) = decode_rs_block(&word, &[1.0; RS_BLOCK_BYTES]).unwrap();
        assert_eq!(decoded, data);
        assert_eq!(changed, 4);
    }

    #[test]
    fn eight_low_confidence_erasures_are_recovered() {
        let data = [0xA5u8; RS_DATA_BYTES];
        let mut word = crate::chord::encode_rs_block(&data).unwrap();
        let mut confidence = [1.0; RS_BLOCK_BYTES];
        for (index, position) in [0, 3, 7, 12, 18, 23, 28, 31].into_iter().enumerate() {
            word[position] ^= 0x40 + index as u8;
            confidence[position] = 0.0;
        }

        let (decoded, changed) = decode_rs_block(&word, &confidence).unwrap();
        assert_eq!(decoded, data);
        assert_eq!(changed, 8);
    }

    #[test]
    fn six_erasures_and_one_unknown_error_fit_the_check_budget() {
        let data = [0x37u8; RS_DATA_BYTES];
        let mut word = crate::chord::encode_rs_block(&data).unwrap();
        let mut confidence = [1.0; RS_BLOCK_BYTES];
        for (index, position) in [1, 4, 8, 15, 21, 30].into_iter().enumerate() {
            word[position] ^= 0x11 + index as u8;
            confidence[position] = 0.0;
        }
        word[26] ^= 0xBC;

        let (decoded, changed) = decode_rs_block(&word, &confidence).unwrap();
        assert_eq!(decoded, data);
        assert_eq!(changed, 7);
    }

    #[test]
    fn crc_rejects_a_wrong_hard_candidate_and_allows_erasure_recovery() {
        let mut original = [0u8; RS_DATA_BYTES];
        let crc = crate::protocol::crc16(&original[..RS_DATA_BYTES - 2]);
        original[RS_DATA_BYTES - 2..].copy_from_slice(&crc.to_le_bytes());

        let mut alternative = original;
        alternative[0] ^= 0xA7;

        let original_word = crate::chord::encode_rs_block(&original).unwrap();
        let alternative_word = crate::chord::encode_rs_block(&alternative).unwrap();
        let differences: Vec<_> = (0..RS_BLOCK_BYTES)
            .filter(|index| original_word[*index] != alternative_word[*index])
            .collect();
        assert_eq!(differences.len(), 9);

        // Five changed symbols put the received word four symbols away from the alternative codeword. Hard RS decoding therefore finds that alternative, whose payload CRC was deliberately left unchanged.
        let mut received = original_word;
        let mut confidence = [1.0; RS_BLOCK_BYTES];
        for &position in differences.iter().take(5) {
            received[position] = alternative_word[position];
            confidence[position] = 0.0;
        }

        assert_eq!(
            decode_rs_block(&received, &confidence).unwrap().0,
            alternative,
        );

        let mut valid_crc = |data: &[u8; RS_DATA_BYTES]| {
            let end = RS_DATA_BYTES - 2;
            crate::protocol::crc16(&data[..end])
                == u16::from_le_bytes([data[end], data[end + 1]])
        };
        let recovered = decode_rs_block_validated(
            &received, &confidence, &mut valid_crc,
        ).unwrap();

        assert_eq!(recovered.0, original);
        assert_eq!(recovered.1, 5);
    }

    #[test]
    fn validator_can_refuse_an_undamaged_codeword() {
        let data = [0x12u8; RS_DATA_BYTES];
        let word = crate::chord::encode_rs_block(&data).unwrap();
        assert!(decode_rs_block_validated(
            &word, &[1.0; RS_BLOCK_BYTES], &mut |_| false,
        ).is_err());
    }

    #[test]
    fn finite_field_tables_match_polynomial_multiplication() {
        for left in 0..=255u16 {
            for right in 0..=255u16 {
                let mut a = left;
                let mut b = right;
                let mut expected = 0u16;
                while b != 0 {
                    if b & 1 != 0 {
                        expected ^= a;
                    }
                    b >>= 1;
                    a <<= 1;
                    if a & 0x100 != 0 {
                        a ^= 0x11D;
                    }
                }
                assert_eq!(mul(left as u8, right as u8), expected as u8);
            }
        }
    }
}