//! Runs the real programs, kills them at bad moments, and compares the result with
//! an ordinary render, byte for byte.

use rainbrot_core::canvas::Range;
use rainbrot_core::project::Project;
use rainbrot_core::render::Renderer;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROGRAM: &str = env!("CARGO_BIN_EXE_rainbrot");

/// Killed when dropped, without a chance to tidy up.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Place(PathBuf);

impl Place {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rainbrot-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn project(&self, name: &str, from: &str, changes: &[(&str, &str)]) -> PathBuf {
        let mut text = std::fs::read_to_string(format!("../../projects/{from}.toml")).unwrap();
        for (a, b) in changes {
            assert!(text.contains(a), "{a}");
            text = text.replace(a, b);
        }
        let to = self.0.join(format!("{name}.toml"));
        std::fs::write(&to, text).unwrap();
        to
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn serve(port: u16, out: &Path, projects: &[&Path], more: &[&str]) -> Running {
    let mut child = Command::new(PROGRAM)
        .arg("serve")
        .args(projects)
        .args(["--listen", &format!("127.0.0.1:{port}"), "--output"])
        .arg(out)
        .args(more)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until it listens, then keep reading so that it never blocks
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines().map_while(Result::ok);
    let server = Running(child);
    let ready = lines.by_ref().inspect(|l| eprintln!("server: {l}")).any(|l| l.contains("rainbrot work"));
    assert!(ready, "the server did not start");
    std::thread::spawn(move || lines.for_each(|l| eprintln!("server: {l}")));
    server
}

fn worker(port: u16) -> Running {
    let url = format!("http://127.0.0.1:{port}");
    Running(Command::new(PROGRAM).args(["work", &url]).stderr(Stdio::null()).spawn().unwrap())
}

fn run(args: &[&str]) {
    assert!(Command::new(PROGRAM).args(args).stderr(Stdio::null()).status().unwrap().success());
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !ready() {
        assert!(begun.elapsed() < Duration::from_secs(60), "waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn page(port: u16) -> String {
    let answer = ureq::get(format!("http://127.0.0.1:{port}/")).call();
    answer.unwrap().body_mut().read_to_string().unwrap()
}

/// How far the first job is, in percent.
fn progress(port: u16) -> f64 {
    let page = page(port);
    let end = page.find("% of").expect("a job is on the page");
    let start = page[..end].rfind("<p>").unwrap() + 3;
    page[start..end].parse().unwrap()
}

#[test]
fn killed_workers_and_a_killed_server_change_nothing() {
    let place = Place::new("kill");
    let still = place.project(
        "a-still",
        "bokeh",
        &[
            ("width = 800", "width = 120"),
            ("height = 800", "height = 120"),
            ("samples = 40000000", "samples = 3000000"),
        ],
    );
    let film = place.project(
        "film",
        "flat-to-4d",
        &[("= 640", "= 60"), ("samples = 4000000", "samples = 60000"), ("fps = 24", "fps = 2")],
    );
    let out = place.0.join("out");
    let port = free_port();
    let quick = ["--lease", "0.3", "--timeout", "1"];

    let server = serve(port, &out, &[&still], &quick);
    let first = worker(port);
    let second = worker(port);
    wait_for("some progress", || progress(port) > 5.0);
    // Both in the middle of something
    drop(first);
    let third = worker(port);
    wait_for("more progress", || progress(port) > 25.0);
    drop(server);
    std::thread::sleep(Duration::from_millis(300));
    let server = serve(port, &out, &[], &quick);
    let kept = progress(port);
    assert!((25.0..100.0).contains(&kept), "{kept}% after the restart");
    drop(second);
    run(&["submit", &format!("http://127.0.0.1:{port}"), film.to_str().unwrap()]);
    let fourth = worker(port);
    wait_for("the end", || page(port).matches("pictures ready").count() == 2);
    drop((third, fourth, server));

    let alone = place.0.join("alone");
    let alone = alone.to_str().unwrap();
    run(&["render", still.to_str().unwrap(), "-o", alone]);
    run(&["animate", film.to_str().unwrap(), "-o", alone]);
    let same = |a: &str, b: &str| {
        let a = std::fs::read(out.join(a)).unwrap_or_else(|e| panic!("{a}: {e}"));
        assert!(a == std::fs::read(Path::new(alone).join(b)).unwrap(), "{b} differs");
    };
    for view in ["sharp", "bokeh"] {
        same(&format!("a-still/{view}.rain"), &format!("{view}.rain"));
        same(&format!("a-still/{view}.png"), &format!("{view}.png"));
    }
    for n in 0..12 {
        same(&format!("film/main/{n:05}.rain"), &format!("main/{n:05}.rain"));
        same(&format!("film/main/{n:05}.png"), &format!("main/{n:05}.png"));
    }
    assert_eq!(std::fs::read_dir(out.join("a-still/unfinished")).unwrap().count(), 0);
}

#[test]
fn a_finished_job_can_get_more_samples_but_not_other_settings() {
    let place = Place::new("more");
    let with = |samples: &str, cap: &str| {
        let changes =
            [("= 640", "= 50"), ("samples = 4000000", samples), ("= 5000", cap), ("fps = 24", "fps = 0.5")];
        place.project("job", "flat-to-4d", &changes)
    };
    let out = place.0.join("out");
    let port = free_port();
    let once = |project: &Path| {
        let server = serve(port, &out, &[project], &["--once"]);
        run(&["work", &format!("http://127.0.0.1:{port}"), "--once"]);
        wait_for("the pictures", || page(port).contains("pictures ready"));
        drop(server);
    };
    once(&with("samples = 20000", "= 5000"));
    let project = with("samples = 70000", "= 5000");
    once(&project);
    let alone = place.0.join("alone");
    run(&["animate", project.to_str().unwrap(), "-o", alone.to_str().unwrap()]);
    for n in 0..3 {
        let file = format!("main/{n:05}.rain");
        let a = std::fs::read(out.join("job").join(&file)).unwrap();
        assert!(a == std::fs::read(alone.join(&file)).unwrap(), "{file} differs");
    }
    let other = with("samples = 70000", "= 5001");
    let address = format!("127.0.0.1:{}", free_port());
    let refused = Command::new(PROGRAM)
        .arg("serve")
        .arg(&other)
        .arg("-o")
        .arg(&out)
        .args(["--listen", &address])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("already another job"));
}

#[test]
fn results_are_counted_once_and_strange_ones_are_refused() {
    let place = Place::new("strange");
    let changes = [("= 640", "= 40"), ("samples = 4000000", "samples = 5000")];
    let file = place.project("job", "flat-to-4d", &changes);
    // Without its animation it is a still
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.split("[animation]").next().unwrap()).unwrap();
    let port = free_port();
    let _server = serve(port, &place.0.join("out"), &[&file], &[]);
    let p = Project::from_toml(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let post = |path: &str, p: &Project, ranges: &[(u64, u64)]| {
        let mut r = Renderer::new(p.clone()).unwrap();
        for &(start, count) in ranges {
            r.expose(Range { beam: 0, start, count }).unwrap();
        }
        let mut body = zstd::Encoder::new(Vec::new(), 1).unwrap();
        r.exposures()[0].write(&mut body).unwrap();
        send(port, path, &body.finish().unwrap())
    };
    let job = "/result/job/0";
    assert_eq!(post(job, &p, &[(1000, 500)]), 200);
    assert_eq!(post(job, &p, &[(1000, 500)]), 409, "the same again");
    assert_eq!(post(job, &p, &[(0, 1001)]), 409, "one sample twice");
    assert_eq!(post(job, &p, &[(4000, 1001)]), 400, "past the end");
    assert_eq!(post("/result/job/1", &p, &[(0, 10)]), 404);
    assert_eq!(post("/result/other/0", &p, &[(0, 10)]), 404);
    let mut q = p.clone();
    q.photons.tertiary_gain = 2.0;
    assert_eq!(post(job, &q, &[(0, 10)]), 400, "another project");
    assert_eq!(send(port, job, b"nonsense"), 400);
    assert_eq!(send(port, "/jobs/.hidden", b""), 409);
    assert_eq!(progress(port), 10.0);
    // The rest in two parts
    assert_eq!(post(job, &p, &[(0, 1000), (1500, 500)]), 200);
    assert_eq!(post(job, &p, &[(2000, 3000)]), 200);
    wait_for("the picture", || page(port).contains("pictures ready"));
    assert!(ureq::get(format!("http://127.0.0.1:{port}/picture/job/main")).call().is_ok());
}

fn send(port: u16, path: &str, body: &[u8]) -> u16 {
    let config = ureq::Agent::config_builder().http_status_as_error(false).build();
    let agent: ureq::Agent = config.into();
    let mut answer = agent.post(format!("http://127.0.0.1:{port}{path}")).send(body).unwrap();
    let mut text = String::new();
    answer.body_mut().as_reader().read_to_string(&mut text).unwrap();
    answer.status().as_u16()
}
