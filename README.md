# rainbrot

Nebulabrot renders of a quaternion burning ship, Z → (|Zr| + |Zi|i + |Zj|j + |Zk|k)² + c.

This is the start of the 4D version, written in Rust. The original 2D program is
still here, unchanged: see [the 2D version](#the-2d-version).

## Quick start

```
nix develop            # or use your own cargo
cargo run --release -- render projects/first-still.toml -o out
cargo test --release
```

`cargo run --release -p rainbrot-explorer -- projects/bokeh.toml` opens the explorer.

`render` writes a raw canvas (`.rain`, 64-bit photon counts) and a PNG for each view.
The `.rain` format differs from the 2D version's.

| Command | What it does |
| --- | --- |
| `render project.toml` | Renders every beam to its full sample count |
| `render project.toml --beam 0 --start 1000000 --count 500000` | Renders one batch |
| `render project.toml --gpu` | Renders on the GPU, through Vulkan |
| `animate project.toml` | Renders keyframes to numbered pictures and a video |
| `serve a.toml b.toml` | Hands out work to other computers and merges the results |
| `work http://server:7878` | Renders for a coordinator (`--gpu` for the GPU) |
| `submit http://server:7878 c.toml` | Gives a running coordinator another project |
| `bench project.toml` | Times the GPU against the CPU and compares the results |
| `merge a.rain b.rain -o sum.rain` | Adds batches, and refuses any sample counted twice |
| `develop sum.rain -o sum.png --exposure 2` | Makes a PNG with another brightness |
| `compare a.rain b.rain c.rain` | Measures how far each canvas is from the first |
| `scene project.toml --kind tesseract` | Sends a test scene through the cameras (or `--kind lights`) |
| `samples project.toml` | Prints c values as CSV |
| `orbit project.toml 42` | Prints the orbit of sample 42 as CSV |

## Conventions

- Orbits are numbered from Z₁ = c. Escape time is the first n with |Zₙ| > bailout.
- Only escaping orbits are drawn, from Z₂ to the last point inside the bailout.
- Sample n of a beam depends only on the beam's seed and n, so batches are ranges
  of sample numbers, and splitting them differently gives identical canvases.
- The last camera coordinate is the viewing axis. Turns are applied in order.

- A lens blurs each point by how far it is from the focus: a `shell` around the
  camera or a `flat` depth. Its `ripple` is multiplied by the emulsion's
  `wavelength`, so diffraction rings follow escape time.
- Projections: `orthographic`, `perspective`, `equidistant`, `stereographic`,
  `mirror-ball` and `equal-volume` (also written `equal-area`).

- The GPU version follows the same orbits and makes the same photons as the CPU.
  A few photons in 100,000 can land one pixel away, because cameras and bokeh use
  32-bit floats there. Do not mix CPU and GPU batches if you need identical cells.

Working so far: c beams, 32 and 64-bit floating-point kernels, 128, 256 and 512-bit
fixed-point kernels, all camera projections, both bokeh stages, photon gains, the
emulsion ramp, mergeable canvases, and a GPU version of everything except the
fixed-point kernels. Keyframes, the explorer and the coordinator work too.

On the GPU version, the CPU's threads draw c and decide most orbits, while the GPU
makes the photons and helps with long orbits. It gains most when each point makes
many photons. To compare it with the CPU, the first run is heavy on orbits, the
second is mixed and the third is heavy on photons:

```
cargo run --release -- bench projects/width-f64-long.toml --count 2000000
cargo run --release -- bench projects/bokeh.toml --count 10000000
cargo run --release -- bench projects/bokeh-dense.toml --count 200000
RAINBROT_REQUIRE_GPU=1 cargo test --release -p rainbrot-gpu
```

## Explorer

Drag to swing the 3D camera around the focus, and hold Shift to do the same in 4D.
The Flying section in the window lists every control. The picture restarts from the
orbits it already knows when a camera, lens or colour changes, and searches again
only when a beam or the fractal changes.

- The preview is smaller and has a lower iteration cap than the project. Both are
  settings of the explorer and are not saved. Brightness is not saved either: pass it
  to `render` as `--exposure`.
- Save writes a project for `render`. Comments and keyframes are not kept, so it asks
  before it replaces a file.
- "What is shown" has the debug scenes: c points, one orbit, a tesseract and lights.

## Animation

An `[animation]` table changes any number in a project over time: cameras, focus,
beams, gains or emulsion. `projects/flat-to-4d.toml` is a complete example.

```
[animation]
seconds = 6
fps = 24

[[animation.track]]
path = "view.main.camera4.lens.distance"
keys = [[0, 3.0], [2.5, 3.4], [6, 2.8]]   # seconds, value
```

- Views go by name in a path, and beams, turns and emulsion stops by number, from 0:
  `beam.0.sigma`, `view.main.camera4.turns.0.degrees`.
- `curve` is `smooth` (the default), `linear` or `hold`. `log = true` suits zooms.
- `animate --every 12 --quality 0.1` gives a quick preview. Frames in a row that
  differ only in their views share their orbits.
- Frames that are already done are kept, so a stopped render carries on. `--first`
  and `--last` render a part. Raw canvases take 24 bytes per pixel and frame.
- `render --frame 40` renders one frame, with the same canvas as in the animation.

## Several computers

On the computer that collects the results:

```
cargo run --release -- serve projects/bokeh.toml projects/flat-to-4d.toml -o out --listen 0.0.0.0:7878
```

On each computer that renders, which can include the first one:

```
cargo run --release -- work http://192.168.1.5:7878 --gpu
```

Open the same address in a browser for progress and the newest pictures.

- There is no password, and results are trusted. Without `--listen` only the same
  computer can connect. Use `0.0.0.0` only on a network you trust. On NixOS, the port
  also has to be in `networking.firewall.allowedTCPPorts`.
- Each project becomes a folder in `out`, named after its file, with the same files
  that `render` and `animate` write. Several projects are done in the order of their
  names.
- Workers and the server can be stopped at any time. Samples that a worker had not
  sent go to someone else after a minute (`--timeout`). A restarted server carries on
  with every unfinished job in its folder, and workers keep trying for 10 minutes.
- Every sample is counted exactly once. With only CPU workers, or only GPU workers of
  one kind, the canvases are identical to those of one computer. A mix can move a few
  photons in 100,000 by a pixel.
- To add samples to a finished job, raise `samples` in the project and submit it under
  the same name. A project with other settings needs another name.
- Workers must run the same version of rainbrot as the server.

## The 2D version

A fractal generator using the buddhabrot method to render various fractal formulae


````
Usage: rainbrot-gen [-v?] [-b BAILOUT] [-f {mandelbrot,ship,custom}]
            [-i ITER1,ITER2[,...]] [-r RUNS] [-s WIDTHxHEIGHT] [-t THREADS]
            [-w RE_MIN,IM_MIN,RE_MAX,IM_MAX] [-x SEED] [--bail=BAILOUT]
            [--function={mandelbrot,ship,custom}] [--iter=ITER1,ITER2[,...]]
            [--runs=RUNS] [--size=WIDTHxHEIGHT] [--threads=THREADS]
            [--window=RE_MIN,IM_MIN,RE_MAX,IM_MAX] [--seed=SEED] [--verbose]
            [--help] [--usage]

rainbrot -- A program to generate histogram of probabilities that certain
region of Gauss plane will be the solution of an iteration of a random sampled
point using a specified complex iterative equation.

  -b, --bail=BAILOUT         Maximal absolute value, which will cause a point
                             to be discarded after reaching it
  -f, --function={mandelbrot,ship,custom}
  -i, --iter=ITER1,ITER2[,...]   Bands of iteration depths
  -r, --runs=RUNS            Number of starting points to be iterated (O means
                             until stop via Ctrl+C)
  -s, --size=WIDTHxHEIGHT    Size of image in pixels
  -t, --threads=THREADS      Number of threads to run the iterator in
  -w, --window=RE_MIN,IM_MIN,RE_MAX,IM_MAX
                             Displayed area of the Gauss plane
  -x, --seed=SEED            Starting seed for the random number generator
  -v, --verbose              Produce verbose output
  -?, --help                 Give this help list
      --usage                Give a short usage message

Mandatory or optional arguments to long options are also mandatory or optional
for any corresponding short options.
````
