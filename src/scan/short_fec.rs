//! Fixed-array shortened address correction with selectable check budgets.
//! Four data bytes occupy the retained codeword positions 20 through 23. Zero, two, four or eight parity bytes occupy positions beginning at 24. Field points remain 2^(position+1) under polynomial 0x11D, including omitted leading zero positions. The eight-check form matches the BWS3 address code.
//! Nonzero check budgets use syndrome recurrence, an inverse-point root search and a bounded Vandermonde magnitude solve. Hard correction is attempted first, followed by low-confidence erasure prefixes. Accepted patterns obey 2E + S <= parity. Zero parity performs validation without correction.
//! Every candidate must satisfy all selected parity checks and the caller's coordinate CRC. Confidence is a hypothesis selector. Arrays are bounded by twelve transmitted bytes and eight checks.
use crate::core::Error;

const RS_BLOCK_BYTES: usize = 12;
const RS_DATA_BYTES: usize = 4;
const CHECKS: usize = 8;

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
    FIELD.exp[position + 21]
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
    parity: usize,
) -> Option<([u8; RS_DATA_BYTES], usize)> {
    let mut reduced = *syndrome;
    let mut length = parity;

    // S[j+1] + X*S[j] removes the contribution at the erased field point X. Unknown contributions retain a geometric sequence with rescaled weight.
    for &position in erased {
        let x = point(position);
        for index in 0..length - 1 {
            reduced[index] = reduced[index + 1] ^ mul(x, reduced[index]);
        }
        length -= 1;
    }

    let (polynomial, degree) = locator(&reduced[..length])?;
    if 2 * degree + erased.len() > parity {
        return None;
    }

    let mut positions = [0usize; CHECKS];
    positions[..erased.len()].copy_from_slice(erased);
    let mut count = erased.len();
    let mut roots = 0usize;

    for position in 0..RS_DATA_BYTES + parity {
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
    if changed == 0 || syndromes(&corrected)[..parity].iter().any(|value| *value != 0) {
        return None;
    }

    let mut data = [0u8; RS_DATA_BYTES];
    data.copy_from_slice(&corrected[..RS_DATA_BYTES]);
    Some((data, changed))
}

/// Corrects one codeword while retaining the caller's confidence convention.
/// Hard correction is attempted first. Erasure candidates have confidence below 0.40, matching the physical decoder's existing low-confidence threshold. Nonfinite confidence is treated as unreliable.
#[cfg(test)]
pub(super) fn decode_rs_block(
    encoded: &[u8],
    confidence: &[f64],
    parity: usize,
) -> Result<([u8; RS_DATA_BYTES], usize), Error> {
    decode_rs_block_validated(encoded, confidence, parity, &mut |_| true)
}

/// Continues erasure hypotheses until a corrected codeword passes validation.
/// The validator receives four corrected address data bytes. It checks the coordinate range and group-bound CRC. After a rejected hard candidate, confidence-selected erasure candidates are still considered.
pub(super) fn decode_rs_block_validated(
    encoded: &[u8],
    confidence: &[f64],
    parity: usize,
    accepted: &mut impl FnMut(&[u8; RS_DATA_BYTES]) -> bool,
) -> Result<([u8; RS_DATA_BYTES], usize), Error> {
    if ![0, 2, 4, 8].contains(&parity)
        || encoded.len() != RS_DATA_BYTES + parity
        || confidence.len() != encoded.len()
    {
        return Err(Error::data("invalid shortened Scan codeword length"));
    }
    if parity == 0 {
        let mut data = [0u8; RS_DATA_BYTES];
        data.copy_from_slice(encoded);
        return if accepted(&data) {
            Ok((data, 0))
        } else {
            Err(Error::data("Scan address CRC was rejected"))
        };
    }
    let mut word = [0u8; RS_BLOCK_BYTES];
    word[..encoded.len()].copy_from_slice(encoded);
    let syndrome = syndromes(&word);

    if syndrome[..parity].iter().all(|value| *value == 0) {
        let mut data = [0u8; RS_DATA_BYTES];
        data.copy_from_slice(&word[..RS_DATA_BYTES]);
        return if accepted(&data) {
            Ok((data, 0))
        } else {
            Err(Error::data("Scan address correction or validation failed"))
        };
    }
    if let Some(decoded) = attempt(&word, &syndrome, &[], parity) {
        if accepted(&decoded.0) {
            return Ok(decoded);
        }
    }

    let mut order = [0usize; RS_BLOCK_BYTES];
    for (index, position) in order.iter_mut().enumerate() {
        *position = index;
    }
    let reliability = |position: usize| {
        let value = confidence.get(position).copied().unwrap_or(1.0);
        if value.is_finite() { value } else { 0.0 }
    };
    order.sort_by(|left, right| {
        reliability(*left).total_cmp(&reliability(*right))
            .then(left.cmp(right))
    });

    let candidates = order.iter()
        .take_while(|position| reliability(**position) < 0.40)
        .count().min(parity);
    for erased in 1..=candidates {
        if let Some(decoded) = attempt(&word, &syndrome, &order[..erased], parity) {
            if accepted(&decoded.0) {
                return Ok(decoded);
            }
        }
    }
    Err(Error::data("Scan address correction or validation failed"))
}

/// Encodes four address bytes using their retained shortened-code field points.
/// The fixed output array contains data followed by the selected parity bytes. Entries beyond that suffix remain zero and stay local.
pub(super) fn encode(
    data: &[u8; RS_DATA_BYTES],
    parity: usize,
) -> Result<[u8; RS_BLOCK_BYTES], Error> {
    if ![0, 2, 4, 8].contains(&parity) {
        return Err(Error::data("unsupported Scan address parity budget"));
    }
    let mut word = [0u8; RS_BLOCK_BYTES];
    word[..RS_DATA_BYTES].copy_from_slice(data);
    if parity == 0 {
        return Ok(word);
    }

    let syndrome = syndromes(&word);
    let mut positions = [0usize; CHECKS];
    for index in 0..parity {
        positions[index] = RS_DATA_BYTES + index;
    }
    let values = magnitudes(&syndrome, &positions, parity)
        .ok_or_else(|| Error::data("Scan address parity solve failed"))?;
    word[RS_DATA_BYTES..RS_DATA_BYTES + parity].copy_from_slice(&values[..parity]);
    Ok(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> [u8; 4] {
        [17, 2, 0xA5, 0x37]
    }

    #[test]
    fn eight_checks_match_the_retained_shortened_encoder() {
        let mut data = [0u8; 24];
        data[20..].copy_from_slice(&source());
        let original = crate::chord::encode_rs_block(&data).unwrap();
        assert_eq!(encode(&source(), 8).unwrap(), original[20..]);
    }

    #[test]
    fn every_check_budget_corrects_its_unknown_error_radius() {
        for parity in [2, 4, 8] {
            let mut word = encode(&source(), parity).unwrap();
            for index in 0..parity / 2 {
                word[index * 2] ^= 0x31 + index as u8;
            }
            let result = decode_rs_block(
                &word[..4 + parity], &[1.0; 12][..4 + parity], parity,
            ).unwrap();
            assert_eq!(result.0, source());
            assert_eq!(result.1, parity / 2);
        }
    }

    #[test]
    fn every_check_budget_corrects_its_erasure_radius() {
        for parity in [2, 4, 8] {
            let mut word = encode(&source(), parity).unwrap();
            let mut confidence = [1.0; 12];
            for index in 0..parity {
                word[index] ^= 0x41 + index as u8;
                confidence[index] = 0.0;
            }
            let result = decode_rs_block_validated(
                &word[..4 + parity], &confidence[..4 + parity], parity,
                &mut |data| *data == source(),
            ).unwrap();
            assert_eq!(result.0, source());
            assert_eq!(result.1, parity);
        }
    }

    #[test]
    fn crc_only_still_requires_the_validator() {
        assert!(decode_rs_block_validated(
            &source(), &[1.0; 4], 0, &mut |_| false,
        ).is_err());
        assert_eq!(
            decode_rs_block_validated(
                &source(), &[1.0; 4], 0, &mut |_| true,
            ).unwrap().0,
            source(),
        );
    }
}