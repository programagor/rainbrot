// Pass 1: runs each slot's orbit for a limited number of steps. The host refills
// slots whose status is not RUNNING.

struct Slot {
    c: array<real, 4>,
    z: array<real, 4>,
    saved: array<real, 4>,
    checkpoint: array<real, 4>,
    n_lo: u32,
    n_hi: u32,
    status: u32,
    checkpoints: u32,
}

struct Params {
    bailout2: real,
    steps: u32,
    cap_lo: u32,
    cap_hi: u32,
    checkpoint_mask: u32,
}

@group(0) @binding(0) var<storage, read_write> slots: array<Slot>;
@group(0) @binding(1) var<storage, read> params: Params;

const RUNNING = 0u;
const ESCAPED = 1u;
const REPEATS = 2u;
const CAPPED = 3u;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let at = id.x;
    if slots[at].status != RUNNING {
        return;
    }
    let c = slots[at].c;
    var z = slots[at].z;
    var saved = slots[at].saved;
    var n_lo = slots[at].n_lo;
    var n_hi = slots[at].n_hi;
    var status = RUNNING;
    let bailout2 = params.bailout2;
    for (var k = 0u; k < params.steps; k++) {
        if !(norm2(z) <= bailout2) {
            status = ESCAPED;
            break;
        }
        if n_hi > params.cap_hi || (n_hi == params.cap_hi && n_lo >= params.cap_lo) {
            status = CAPPED;
            break;
        }
        z = advance(z, c);
        n_lo += 1u;
        if n_lo == 0u {
            n_hi += 1u;
        }
        if z[0] == saved[0] && z[1] == saved[1] && z[2] == saved[2] && z[3] == saved[3] {
            status = REPEATS;
            break;
        }
        // Save again whenever n is a power of two
        if (n_hi == 0u && (n_lo & (n_lo - 1u)) == 0u)
            || (n_lo == 0u && (n_hi & (n_hi - 1u)) == 0u) {
            saved = z;
        }
        if ((n_lo - 1u) & params.checkpoint_mask) == 0u {
            slots[at].checkpoint = z;
            slots[at].checkpoints += 1u;
        }
    }
    slots[at].z = z;
    slots[at].saved = saved;
    slots[at].n_lo = n_lo;
    slots[at].n_hi = n_hi;
    slots[at].status = status;
}
