//! Turns the WGSL sources into SPIR-V whose arithmetic is exact.
//!
//! Vulkan drivers may merge a multiplication and an addition into one step with
//! different rounding, and may do so differently in the two passes. Pass 2 has to
//! retrace pass 1 bit for bit, so every operation is marked `NoContraction`.
//! wgpu cannot ask for that, hence the detour.

use naga::back::spv;
use naga::valid::{Capabilities, ValidationFlags, Validator};

const OP_DECORATE: u32 = 71;
const NO_CONTRACTION: u32 = 42;
/// FNegate, FAdd, FSub, FMul, FDiv, VectorTimesScalar, Dot
const ARITHMETIC: [u32; 7] = [127, 129, 131, 133, 136, 142, 148];

/// `double` picks the type that orbits use: f64 or f32.
pub fn compile(pass: &str, double: bool) -> Result<Vec<u32>, String> {
    let source = format!(
        "{}alias real = {};\n{}\n{pass}",
        if double { "enable wgpu_f64;\n" } else { "" },
        if double { "f64" } else { "f32" },
        include_str!("orbit.wgsl"),
    );
    let module =
        naga::front::wgsl::parse_str(&source).map_err(|e| e.emit_to_string(&source))?;
    let capabilities = if double { Capabilities::FLOAT64 } else { Capabilities::empty() };
    let info = Validator::new(ValidationFlags::all(), capabilities)
        .validate(&module)
        .map_err(|e| e.emit_to_string(&source))?;
    let options = spv::Options {
        lang_version: (1, 3),
        flags: spv::WriterFlags::empty(),
        ..Default::default()
    };
    let words = spv::write_vec(&module, &info, &options, None).map_err(|e| e.to_string())?;
    Ok(forbid_contraction(&words))
}

fn forbid_contraction(words: &[u32]) -> Vec<u32> {
    const HEADER: usize = 5;
    let (mut at, mut first_decoration) = (HEADER, None);
    let mut results = Vec::new();
    while at < words.len() {
        let (op, len) = (words[at] & 0xffff, (words[at] >> 16) as usize);
        if op == OP_DECORATE {
            first_decoration.get_or_insert(at);
        }
        if ARITHMETIC.contains(&op) {
            results.push(words[at + 2]);
        }
        at += len;
    }
    let at = first_decoration.expect("shaders with buffers have decorations");
    let mut out = words[..at].to_vec();
    for id in results {
        out.extend([3 << 16 | OP_DECORATE, id, NO_CONTRACTION]);
    }
    out.extend(&words[at..]);
    out
}
