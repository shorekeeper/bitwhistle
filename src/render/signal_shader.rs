//! Batched radix-two FFT compute shader assembled directly as SPIR-V.
//! One workgroup computes one 2048-point real-input transform. Each workgroup has 128 invocations, within the Vulkan core minimum compute-workgroup limit, and one 2048-element vec2 workgroup array occupying sixteen KiB. Each invocation loads sixteen samples and computes eight butterflies per stage. Eleven stages produce the complete transform.
//! The host supplies Hann-weighted, bit-reversed input and a shared table of 1024 forward complex rotations. The shader reads every rotation from that table.
//! Storage-buffer layout begins with 2048 rotation floats as cosine/sine pairs. Each observation then occupies 2305 floats: 2048 real input samples followed by 257 output levels. WorkgroupId.x selects the observation. The host limits dispatch to eight workgroups and validates the complete input length.
//! Butterfly pairs are disjoint within a stage. A workgroup control barrier follows initial loading and every stage. Acquire/release workgroup-memory semantics order shared data before the next stage reads it. Every barrier sits in uniform control flow.
//! Output uses coherent Hann normalization with sum 1023.5. Non-DC amplitudes have factor two. Estimated sinusoidal peak levels are clamped to -120..0 dBFS. This f32 diagnostic spectrum is display data.
//! The module uses core shader capability and GLSL.std.450 sqrt/log operations. Shader compilation remains the driver's responsibility during lazy pipeline construction.

struct Module {
    words: Vec<u32>,
    next_id: u32,
}

impl Module {
    fn new() -> Self {
        Self {
            words: vec![0x0723_0203, 0x0001_0000, 0, 0, 0],
            next_id: 1,
        }
    }

    fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn op(&mut self, opcode: u16, operands: &[u32]) {
        self.words.push(((operands.len() as u32 + 1) << 16) | opcode as u32);
        self.words.extend_from_slice(operands);
    }

    fn value(&mut self, opcode: u16, ty: u32, operands: &[u32]) -> u32 {
        let id = self.id();
        let mut arguments = vec![ty, id];
        arguments.extend_from_slice(operands);
        self.op(opcode, &arguments);
        id
    }

    fn uint(&mut self, ty: u32, value: u32) -> u32 {
        self.value(43, ty, &[value])
    }

    fn float(&mut self, ty: u32, value: f32) -> u32 {
        self.value(43, ty, &[value.to_bits()])
    }

    fn text(&mut self, opcode: u16, prefix: &[u32], text: &str, suffix: &[u32]) {
        let mut operands = prefix.to_vec();
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        for bytes in bytes.chunks_exact(4) {
            operands.push(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        }
        operands.extend_from_slice(suffix);
        self.op(opcode, &operands);
    }

    fn finish(mut self) -> Vec<u32> {
        self.words[3] = self.next_id;
        self.words
    }
}

pub(super) fn spectrum() -> Vec<u32> {
    let mut m = Module::new();
    let glsl = m.id();
    let void = m.id();
    let function = m.id();
    let float = m.id();
    let uint = m.id();
    let boolean = m.id();
    let uint3 = m.id();
    let complex = m.id();
    let input_uint = m.id();
    let input_uint3 = m.id();
    let runtime = m.id();
    let block = m.id();
    let buffer_pointer = m.id();
    let value_pointer = m.id();
    let shared_array = m.id();
    let shared_pointer = m.id();
    let complex_pointer = m.id();
    let local_index = m.id();
    let group_id = m.id();
    let storage = m.id();
    let shared = m.id();
    let main = m.id();

    m.op(17, &[1]);
    m.text(11, &[glsl], "GLSL.std.450", &[]);
    m.op(14, &[0, 1]);
    m.text(15, &[5, main], "main", &[local_index, group_id]);
    m.op(16, &[main, 17, 128, 1, 1]);

    m.op(71, &[local_index, 11, 29]);
    m.op(71, &[group_id, 11, 26]);
    m.op(71, &[runtime, 6, 4]);
    m.op(71, &[block, 3]);
    m.op(72, &[block, 0, 35, 0]);
    m.op(71, &[storage, 34, 0]);
    m.op(71, &[storage, 33, 0]);

    m.op(19, &[void]);
    m.op(33, &[function, void]);
    m.op(22, &[float, 32]);
    m.op(21, &[uint, 32, 0]);
    m.op(20, &[boolean]);
    m.op(23, &[uint3, uint, 3]);
    m.op(23, &[complex, float, 2]);
    m.op(32, &[input_uint, 1, uint]);
    m.op(32, &[input_uint3, 1, uint3]);
    m.op(29, &[runtime, float]);
    m.op(30, &[block, runtime]);
    m.op(32, &[buffer_pointer, 2, block]);
    m.op(32, &[value_pointer, 2, float]);

    let zero = m.uint(uint, 0);
    let one = m.uint(uint, 1);
    let size = m.uint(uint, 2048);
    let bins = m.uint(uint, 257);
    let observation_stride = m.uint(uint, 2305);
    let workgroup_scope = m.uint(uint, 2);
    let workgroup_semantics = m.uint(uint, 0x108);

    m.op(28, &[shared_array, complex, size]);
    m.op(32, &[shared_pointer, 4, shared_array]);
    m.op(32, &[complex_pointer, 4, complex]);
    m.op(59, &[input_uint, local_index, 1]);
    m.op(59, &[input_uint3, group_id, 1]);
    m.op(59, &[buffer_pointer, storage, 2]);
    m.op(59, &[shared_pointer, shared, 4]);

    let zero_float = m.float(float, 0.0);
    let one_float = m.float(float, 1.0);
    let two_float = m.float(float, 2.0);
    let window_sum = m.float(float, 1023.5);
    let amplitude_floor = m.float(float, 1e-6);
    let db_factor = m.float(float, 20.0 / std::f32::consts::LN_10);
    let db_floor = m.float(float, -120.0);

    let mut offsets = [0u32; 16];
    for (index, offset) in offsets.iter_mut().enumerate() {
        *offset = m.uint(uint, index as u32 * 128);
    }
    let mut stages = Vec::new();
    for exponent in 1..=11 {
        let width = 1u32 << exponent;
        stages.push((
            m.uint(uint, width),
            m.uint(uint, width / 2),
            m.uint(uint, 2 * 2048 / width),
        ));
    }

    m.op(54, &[void, main, 0, function]);
    let entry = m.id();
    m.op(248, &[entry]);

    let local = m.value(61, uint, &[local_index]);
    let groups = m.value(61, uint3, &[group_id]);
    let group = m.value(81, uint, &[groups, 0]);
    let group_offset = m.value(132, uint, &[group, observation_stride]);
    let input_base = m.value(128, uint, &[size, group_offset]);

    for offset in offsets {
        let index = m.value(128, uint, &[local, offset]);
        let input_index = m.value(128, uint, &[input_base, index]);
        let address = m.value(65, value_pointer, &[storage, zero, input_index]);
        let sample = m.value(61, float, &[address]);
        let value = m.value(80, complex, &[sample, zero_float]);
        let destination = m.value(65, complex_pointer, &[shared, index]);
        m.op(62, &[destination, value]);
    }
    m.op(224, &[workgroup_scope, workgroup_scope, workgroup_semantics]);

    for (width, half, twiddle_stride) in stages {
        for offset in offsets.iter().take(8) {
            let butterfly = m.value(128, uint, &[local, *offset]);
            let group = m.value(134, uint, &[butterfly, half]);
            let within = m.value(137, uint, &[butterfly, half]);
            let base = m.value(132, uint, &[group, width]);
            let left_index = m.value(128, uint, &[base, within]);
            let right_index = m.value(128, uint, &[left_index, half]);

            let left_address = m.value(65, complex_pointer, &[shared, left_index]);
            let right_address = m.value(65, complex_pointer, &[shared, right_index]);
            let left = m.value(61, complex, &[left_address]);
            let right = m.value(61, complex, &[right_address]);
            let lr = m.value(81, float, &[left, 0]);
            let li = m.value(81, float, &[left, 1]);
            let rr = m.value(81, float, &[right, 0]);
            let ri = m.value(81, float, &[right, 1]);

            let twiddle_index = m.value(132, uint, &[within, twiddle_stride]);
            let sine_index = m.value(128, uint, &[twiddle_index, one]);
            let cosine_address = m.value(65, value_pointer, &[storage, zero, twiddle_index]);
            let sine_address = m.value(65, value_pointer, &[storage, zero, sine_index]);
            let cosine = m.value(61, float, &[cosine_address]);
            let sine = m.value(61, float, &[sine_address]);

            let rc = m.value(133, float, &[rr, cosine]);
            let is = m.value(133, float, &[ri, sine]);
            let rs = m.value(133, float, &[rr, sine]);
            let ic = m.value(133, float, &[ri, cosine]);
            let real = m.value(131, float, &[rc, is]);
            let imaginary = m.value(129, float, &[rs, ic]);

            let left_real = m.value(129, float, &[lr, real]);
            let left_imaginary = m.value(129, float, &[li, imaginary]);
            let right_real = m.value(131, float, &[lr, real]);
            let right_imaginary = m.value(131, float, &[li, imaginary]);
            let first = m.value(80, complex, &[left_real, left_imaginary]);
            let second = m.value(80, complex, &[right_real, right_imaginary]);
            m.op(62, &[left_address, first]);
            m.op(62, &[right_address, second]);
        }
        m.op(224, &[workgroup_scope, workgroup_scope, workgroup_semantics]);
    }

    for offset in offsets.iter().take(3) {
        let index = m.value(128, uint, &[local, *offset]);
        let active = m.value(176, boolean, &[index, bins]);
        let output = m.id();
        let merge = m.id();
        m.op(247, &[merge, 0]);
        m.op(250, &[active, output, merge]);
        m.op(248, &[output]);

        let address = m.value(65, complex_pointer, &[shared, index]);
        let value = m.value(61, complex, &[address]);
        let real = m.value(81, float, &[value, 0]);
        let imaginary = m.value(81, float, &[value, 1]);
        let real_square = m.value(133, float, &[real, real]);
        let imaginary_square = m.value(133, float, &[imaginary, imaginary]);
        let power = m.value(129, float, &[real_square, imaginary_square]);
        let magnitude = m.value(12, float, &[glsl, 31, power]);
        let dc = m.value(170, boolean, &[index, zero]);
        let factor = m.value(169, float, &[dc, one_float, two_float]);
        let scaled = m.value(133, float, &[magnitude, factor]);
        let amplitude = m.value(136, float, &[scaled, window_sum]);
        let bounded = m.value(12, float, &[glsl, 40, amplitude, amplitude_floor]);
        let logarithm = m.value(12, float, &[glsl, 28, bounded]);
        let db = m.value(133, float, &[logarithm, db_factor]);
        let level = m.value(12, float, &[glsl, 43, db, db_floor, zero_float]);
        let output_base = m.value(128, uint, &[input_base, size]);
        let output_index = m.value(128, uint, &[output_base, index]);
        let destination = m.value(65, value_pointer, &[storage, zero, output_index]);
        m.op(62, &[destination, level]);
        m.op(249, &[merge]);
        m.op(248, &[merge]);
    }

    m.op(253, &[]);
    m.op(56, &[]);
    m.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn FFT_module_has_complete_instructions_and_twelve_shared_memory_barriers() {
        let words = spectrum();
        assert_eq!(words[0], 0x0723_0203);
        assert_eq!(words[1], 0x0001_0000);

        let mut at = 5usize;
        let mut barriers = 0usize;
        while at < words.len() {
            let count = (words[at] >> 16) as usize;
            assert!(count > 0 && at + count <= words.len());
            barriers += usize::from(words[at] & 0xFFFF == 224);
            at += count;
        }
        assert_eq!(at, words.len());
        assert_eq!(barriers, 12);
    }
}