// Pass 2: replays pieces of escaping orbits and turns their points into photons.
// A slot stops when its work budget is spent, and carries on in the next round.
// Orbits use `real`; everything after them uses f32.

struct Slot {
    c: array<real, 4>,
    z: array<real, 4>,
    n_lo: u32,
    n_hi: u32,
    end_lo: u32,
    end_hi: u32,
    key: array<u32, 2>,
    // Where to carry on within point n
    view: u32,
    secondary: u32,
    // Tertiary photons per secondary for r, g, b: certain ones, and the chance
    // of one more in units of 2^-32
    whole: array<u32, 3>,
    chance: array<u32, 3>,
    wavelength: f32,
    status: u32,
    landed: u32,
    pad: u32,
}

struct Camera {
    rotation: array<vec4<f32>, 4>,
    position: vec4<f32>,
    projection: u32,
    // 0 is no lens, 1 a shell of focus, 2 a flat focus
    lens: u32,
    focal_length: f32,
    distance: f32,
    aperture: f32,
    ripple: f32,
    pad0: u32,
    pad1: u32,
}

struct View {
    camera4: Camera,
    camera3: Camera,
    // Pixels per unit, and the first cell of this view's canvas
    scale: f32,
    first_cell: u32,
    width: u32,
    height: u32,
}

struct Params {
    budget: u32,
    views: u32,
    secondary_whole: u32,
    secondary_chance: u32,
}

@group(0) @binding(0) var<storage, read_write> slots: array<Slot>;
@group(0) @binding(1) var<storage, read> params: Params;
@group(0) @binding(2) var<storage, read> views: array<View>;
// Two words for each cell, low then high
@group(0) @binding(3) var<storage, read_write> canvas: array<atomic<u32>>;
// Where each row starts: ROWS + 1 entries for the disk, then as many for the ball
@group(0) @binding(4) var<storage, read> row_starts: array<u32>;
// Share of light within each distance, in units of 2^-32
@group(0) @binding(5) var<storage, read> shares: array<u32>;

const RUNNING = 0u;
const DONE = 1u;
const TAU = 6.283185307179586;

const SECONDARY_COUNT = 0u;
const TERTIARY_COUNT = 1u;
const SECONDARY_PLACE = 2u;
const TERTIARY_PLACE = 3u;

// ---------- random numbers ----------

fn mul_wide(a: u32, b: u32) -> vec2<u32> {
    let a0 = a & 0xffffu;
    let a1 = a >> 16u;
    let b0 = b & 0xffffu;
    let b1 = b >> 16u;
    let low = a0 * b0;
    let mid1 = a1 * b0 + (low >> 16u);
    let mid2 = a0 * b1 + (mid1 & 0xffffu);
    return vec2(a * b, a1 * b1 + (mid1 >> 16u) + (mid2 >> 16u));
}

fn philox(counter: vec4<u32>, key: vec2<u32>) -> vec4<u32> {
    var x = counter;
    var k = key;
    for (var round = 0; round < 10; round++) {
        if round > 0 {
            k += vec2(0x9E3779B9u, 0xBB67AE85u);
        }
        let p0 = mul_wide(0xD2511F53u, x.x);
        let p1 = mul_wide(0xCD9E8D57u, x.z);
        x = vec4(p1.y ^ x.y ^ k.x, p1.x, p0.y ^ x.w ^ k.y, p0.x);
    }
    return x;
}

fn unit(bits: u32) -> f32 {
    return (f32(bits) + 0.5) * 2.3283064365386963e-10;
}

// ---------- cameras ----------

fn sensor_radius(projection: u32, angle: f32, in_4d: bool) -> f32 {
    switch projection {
        case 2u: {
            return angle;
        }
        case 3u: {
            return 2.0 * tan(0.5 * angle);
        }
        case 5u: {
            if in_4d {
                let a2 = angle * angle;
                var cap = angle - sin(angle) * cos(angle);
                if angle < 0.4 {
                    cap = a2 * angle
                        * (0.6666667 - a2 * (0.13333333 - a2 * (0.012698413 - a2 * 0.0007054674)));
                }
                return pow(1.5 * cap, 0.33333334);
            }
            return 2.0 * sin(0.5 * angle);
        }
        default: {
            return 2.0 * sin(0.5 * angle);
        }
    }
}

struct Sight {
    // Multiplies the sideways coordinates
    scale: f32,
    blur: f32,
    visible: bool,
}

fn look(
    projection: u32,
    lens: u32,
    focal_length: f32,
    distance: f32,
    aperture: f32,
    side: f32,
    depth: f32,
    in_4d: bool,
) -> Sight {
    let far = sqrt(side * side + depth * depth);
    let d = select(depth, far, lens == 1u);
    if projection == 0u {
        return Sight(1.0, select(aperture * abs(d - distance), 0.0, lens == 0u), true);
    }
    let blur = select(aperture * focal_length * abs(1.0 / distance - 1.0 / d), 0.0, lens == 0u);
    if projection == 1u {
        return Sight(focal_length / depth, blur, depth > 0.0);
    }
    if side == 0.0 {
        return Sight(0.0, blur, depth > 0.0);
    }
    let r = sensor_radius(projection, atan2(side, depth), in_4d);
    return Sight(r / side * focal_length, blur, true);
}

// ---------- bokeh ----------

const ROWS = 257u;
const U_STEP = 0.5;
const U_MAX = 128.0;
const V_STEP = 0.1;
const V_TAIL = 200.0;

// Distance in ripple units within which a share `bits` of the light lands
fn look_up(row: u32, bits: u32) -> f32 {
    let start = row_starts[row];
    let last = row_starts[row + 1u] - 1u - start;
    var low = 0u;
    var high = last + 1u;
    while low < high {
        let middle = (low + high) / 2u;
        if shares[start + middle] < bits {
            low = middle + 1u;
        } else {
            high = middle;
        }
    }
    let n = clamp(low, 1u, last);
    let a = shares[start + n - 1u];
    let b = shares[start + n];
    var part = 0.5;
    if b > a {
        part = clamp((f32(bits - min(a, bits)) + 0.5) / f32(b - a), 0.0, 1.0);
    }
    return (f32(n - 1u) + part) * V_STEP;
}

fn scatter_distance(blur: f32, ripple: f32, in_3d: bool, q: u32, choice: u32) -> f32 {
    if ripple <= 0.0 {
        if in_3d {
            return blur * pow(unit(q), 0.33333334);
        }
        return blur * sqrt(unit(q));
    }
    let table = select(0u, ROWS + 1u, in_3d);
    let u = blur / ripple;
    if u >= U_MAX {
        return look_up(table + ROWS - 1u, q) * (blur / U_MAX);
    }
    let position = u / U_STEP;
    let row = u32(position) + u32(unit(choice) < fract(position));
    return look_up(table + row, q) * ripple;
}

fn reach(blur: f32, ripple: f32) -> f32 {
    if ripple <= 0.0 {
        return blur;
    }
    if blur / ripple >= U_MAX {
        return blur * ((U_MAX + V_TAIL) / U_MAX);
    }
    return blur + (V_TAIL + U_STEP) * ripple;
}

// ---------- canvas ----------

// Adds photons at a place on a view's 2D sensor. Returns how many landed.
fn land(v: u32, place: vec2<f32>, channel: u32, photons: u32) -> u32 {
    let width = views[v].width;
    let height = views[v].height;
    let x = place.x * views[v].scale + f32(width) * 0.5;
    let y = f32(height) * 0.5 - place.y * views[v].scale;
    if !(x >= 0.0 && y >= 0.0 && x < f32(width) && y < f32(height)) || photons == 0u {
        return 0u;
    }
    let cell = 2u * (views[v].first_cell + (u32(y) * width + u32(x)) * 3u + channel);
    let before = atomicAdd(&canvas[cell], photons);
    if before + photons < before {
        atomicAdd(&canvas[cell + 1u], 1u);
    }
    return photons;
}

// ---------- the pass ----------

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let at = id.x;
    if slots[at].status != RUNNING {
        return;
    }
    let c = slots[at].c;
    let key = vec2(slots[at].key[0], slots[at].key[1]);
    let wavelength = slots[at].wavelength;
    let whole = slots[at].whole;
    let chance = slots[at].chance;
    let end_lo = slots[at].end_lo;
    let end_hi = slots[at].end_hi;
    var z = slots[at].z;
    var n_lo = slots[at].n_lo;
    var n_hi = slots[at].n_hi;
    var v = slots[at].view;
    var s = slots[at].secondary;
    var status = RUNNING;
    var landed = 0u;
    var work = 0u;

    while work < params.budget {
        if n_lo == end_lo && n_hi == end_hi {
            status = DONE;
            break;
        }
        // Z_1 = c is not drawn
        let drawn = n_hi > 0u || n_lo >= 2u;
        var secondaries = 0u;
        if drawn {
            let bits = philox(vec4(n_lo, n_hi | (SECONDARY_COUNT << 24u), 0u, 0u), key);
            secondaries = params.secondary_whole + u32(bits.x < params.secondary_chance);
        }
        let point = vec4(f32(z[0]), f32(z[1]), f32(z[2]), f32(z[3]));
        while secondaries > 0u && v < params.views && work < params.budget {
            work += 2u;
            // The 4D camera
            let q4 = point - views[v].camera4.position;
            let p4 = vec4(
                dot(views[v].camera4.rotation[0], q4),
                dot(views[v].camera4.rotation[1], q4),
                dot(views[v].camera4.rotation[2], q4),
                dot(views[v].camera4.rotation[3], q4),
            );
            let lens4 = views[v].camera4.lens;
            let sight4 = look(
                views[v].camera4.projection, lens4, views[v].camera4.focal_length,
                views[v].camera4.distance, views[v].camera4.aperture,
                length(p4.xyz), p4.w, true,
            );
            let sharp = p4.xyz * sight4.scale;
            let ripple4 = views[v].camera4.ripple * wavelength;
            let lens3 = views[v].camera3.lens;
            let ripple3 = views[v].camera3.ripple * wavelength;
            if !sight4.visible {
                s = secondaries;
            }
            while s < secondaries && work < params.budget {
                work += 4u;
                var place = sharp;
                if lens4 != 0u {
                    let bits = philox(vec4(n_lo, n_hi | (SECONDARY_PLACE << 24u), s, 0u), key);
                    let r = scatter_distance(sight4.blur, ripple4, true, bits.x, bits.y);
                    let h = 2.0 * unit(bits.z) - 1.0;
                    let ring = sqrt(max(0.0, 1.0 - h * h));
                    let turn = TAU * unit(bits.w);
                    place += r * vec3(ring * cos(turn), ring * sin(turn), h);
                }
                // The 3D camera
                let q3 = place - views[v].camera3.position.xyz;
                let p3 = vec3(
                    dot(views[v].camera3.rotation[0].xyz, q3),
                    dot(views[v].camera3.rotation[1].xyz, q3),
                    dot(views[v].camera3.rotation[2].xyz, q3),
                );
                let sight3 = look(
                    views[v].camera3.projection, lens3, views[v].camera3.focal_length,
                    views[v].camera3.distance, views[v].camera3.aperture,
                    length(p3.xy), p3.z, false,
                );
                let image = p3.xy * sight3.scale;
                let margin = select(0.0, reach(sight3.blur, ripple3), lens3 != 0u);
                let half = vec2(f32(views[v].width), f32(views[v].height)) * 0.5 / views[v].scale
                    + margin;
                if sight3.visible && abs(image.x) <= half.x && abs(image.y) <= half.y {
                    let counts = philox(vec4(n_lo, n_hi | (TERTIARY_COUNT << 24u), s, 0u), key);
                    for (var channel = 0u; channel < 3u; channel++) {
                        let photons = whole[channel] + u32(counts[channel] < chance[channel]);
                        if lens3 == 0u {
                            landed += land(v, image, channel, photons);
                            continue;
                        }
                        work += 2u * photons;
                        for (var t = 0u; t < photons; t++) {
                            let what = (TERTIARY_PLACE + channel) << 24u;
                            let bits = philox(vec4(n_lo, n_hi | what, s, t), key);
                            let r =
                                scatter_distance(sight3.blur, ripple3, false, bits.x, bits.y);
                            let turn = TAU * unit(bits.z);
                            landed +=
                                land(v, image + r * vec2(cos(turn), sin(turn)), channel, 1u);
                        }
                    }
                }
                s += 1u;
            }
            if s >= secondaries {
                s = 0u;
                v += 1u;
            }
        }
        if secondaries > 0u && v < params.views {
            // Out of budget part way through this point
            break;
        }
        v = 0u;
        s = 0u;
        work += 1u;
        z = advance(z, c);
        n_lo += 1u;
        if n_lo == 0u {
            n_hi += 1u;
        }
    }
    slots[at].z = z;
    slots[at].n_lo = n_lo;
    slots[at].n_hi = n_hi;
    slots[at].view = v;
    slots[at].secondary = s;
    slots[at].status = status;
    slots[at].landed = landed;
}
