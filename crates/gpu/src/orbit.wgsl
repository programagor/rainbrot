// The fractal step, shared by both passes. `real` is f32 or f64.

fn advance(z: array<real, 4>, c: array<real, 4>) -> array<real, 4> {
    let r = abs(z[0]);
    let i = abs(z[1]);
    let j = abs(z[2]);
    let k = abs(z[3]);
    let r2 = r + r;
    return array<real, 4>(
        (((r * r - i * i) - j * j) - k * k) + c[0],
        r2 * i + c[1],
        r2 * j + c[2],
        r2 * k + c[3],
    );
}

fn norm2(z: array<real, 4>) -> real {
    return ((z[0] * z[0] + z[1] * z[1]) + z[2] * z[2]) + z[3] * z[3];
}
