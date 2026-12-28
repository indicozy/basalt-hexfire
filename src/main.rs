// The wallpaper (the default), plus --screenshot and --bench through the offscreen FBO path.
mod app;
mod args;
mod feed;
mod fire;
mod glctx;
mod link;
mod layout;
mod pause;
mod dims;
mod net;
mod render;
mod rootwall;
mod shot;
mod sim;
mod synth;
mod watch;
mod wave;

use app::Output as _;
use args::{Args, Mode};
use glctx::GlCtx;
use link::Link;
use net::track::{Intervals, Look};
use net::worker::Worker;
use std::os::unix::io::RawFd;
use std::time::{Duration, Instant};
use render::Renderer;
use rootwall::RootWall;
use shot::Target;
use sim::Sim;

/// The drawn rectangle is the output shrunk by this share per side.
const INSET: f64 = 0.03;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match args::parse(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("hexfire: {e}");
            std::process::exit(2);
        }
    };
    let result = match &args.mode {
        Mode::Wallpaper => wallpaper(&args),
        Mode::Screenshot { file, at } => screenshot(&args, file, *at),
        Mode::Bench { secs } => bench(&args, *secs),
    };
    if let Err(e) = result {
        eprintln!("hexfire: {e}");
        std::process::exit(1);
    }
}

/// The renderer for an output of `size`: the cell centres and pitch of the inset rectangle.
fn setup(gl: &glow::Context, size: (u32, u32), grid: (u32, u32), sim: &mut Sim) -> Result<Renderer, String> {
    let (w, h) = (f64::from(size.0), f64::from(size.1));
    let (l, e) = grid;
    let rect = (INSET * w, INSET * h, w * (1.0 - 2.0 * INSET), h * (1.0 - 2.0 * INSET));
    let lay = layout::grid_layout(l, e, rect.2, rect.3, 0.0).ok_or("the grid does not fit the output")?;
    let centres = layout::centres(l, e, rect).ok_or("the grid has no cell centres")?;
    let dense = sim.look() == Look::Dense;
    Renderer::new(gl, size, lay.pitch, &centres, &mut sim.store, dense, grid)
}

/// The desktop: the fire is drawn into the root background until another program takes it.
fn wallpaper(a: &Args) -> Result<(), String> {
    let watch = (!a.no_pause).then(|| (a.lock_class.as_str(), a.argb_covers));
    let (out, gl) = RootWall::open(watch)?;
    let mut sim = Sim::new(a.seed, a.grid.0, a.grid.1, a.busy, a.fps);
    let rend = setup(&gl, out.size(), a.grid, &mut sim)?;
    // the worker is started only with a server; its wake writes into the pipe the loop polls
    let (rx, tx) = link::pipe()?;
    let worker = match &a.server {
        Some(base) => {
            let key = std::env::var("HEXFIRE_API_KEY").ok();
            Some(Worker::start(base.clone(), key, Intervals::default(), link::waker(tx)))
        }
        None => None,
    };
    let mut wall = Wall {
        out,
        link: Link::new(rx, worker),
        cold_until: Some(Instant::now() + COLD),
    };
    let mut paint = Painter::new(&gl, rend, wall.out.size(), &sim);
    let opts = app::Opts { fps: a.fps, stats: a.stats, until: None };
    app::run(&mut wall, &mut sim, &mut paint, &opts)?;
    Ok(())
}

/// With --rate: the sim follows a model answering at that speed, as the approximate server data would steer it.
fn steer_at_rate(a: &Args, sim: &mut Sim) {
    use net::track::{Level, SourceEvent};
    let Some(rate) = a.rate else { return };
    let (layers, experts) = a.grid;
    let grid = SourceEvent::Grid { layers, experts, look: Look::Experts, level: Level::Approx, model: "preview".into() };
    sim.apply(grid, 0.0);
    let mut rng = synth::Rng::new(a.seed);
    let raw: Vec<f64> = (0..576).map(|_| 0.2 + rng.f64().powi(3) * 4.0).collect();
    let scale = rate * 8.0 * f64::from(layers) / raw.iter().sum::<f64>();
    let cells = raw.iter().map(|v| (v * scale) as f32).collect();
    sim.apply(SourceEvent::Steer { cells, tok_s: rate as f32, active: true }, 0.0);
}

/// One frame at `at` seconds of the synthetic run, fixed steps of 1000/fps, written as a PNG.
fn screenshot(a: &Args, file: &str, at: f64) -> Result<(), String> {
    let (w, h) = a.size;
    let (l, e) = a.grid;
    let fps = a.fps;
    let mut sim = Sim::new(a.seed, l, e, a.busy, fps);
    steer_at_rate(a, &mut sim);
    let ctx = GlCtx::open()?;
    let gl = &ctx.gl;
    let mut rend = setup(gl, a.size, a.grid, &mut sim)?;
    let target = Target::new(gl, w, h)?;
    let frames = (at * fps).round() as u64;
    let ver = sim.layout_version();
    for k in 1..=frames {
        sim.advance(k as f64 * 1000.0 / fps);
    }
    if sim.layout_version() != ver {
        rend.delete(gl);
        rend = setup(gl, a.size, sim.grid(), &mut sim)?;
        rend.upload_base(gl, sim.base());
    }
    let now = frames as f64 * 1000.0 / fps;
    target.bind(gl);
    if sim.take_base_dirty() {
        rend.upload_base(gl, sim.base());
    }
    let band = rend.band(sim.front());
    rend.draw(gl, &mut sim.store, now, 1.0, band);
    let rgb = target.read_rgb(gl);
    target.delete(gl);
    shot::write_png(file, w, h, &rgb)
}

/// The offscreen output: the FBO of the GL context, shown by nothing.
struct Offscreen<'a> {
    gl: &'a glow::Context,
    target: Target,
    renderer: String,
}

impl app::Output for Offscreen<'_> {
    fn x_fd(&self) -> Option<std::os::unix::io::RawFd> {
        None
    }
    fn pump(&mut self) -> Result<app::Pump, String> {
        Ok(app::Pump::default())
    }
    fn begin(&mut self) -> Result<(), String> {
        self.target.bind(self.gl);
        Ok(())
    }
    fn present(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn size(&self) -> (u32, u32) {
        (self.target.w, self.target.h)
    }
    fn renderer_name(&self) -> String {
        self.renderer.clone()
    }
}

/// Until the first source event, or this long, the picture is the cold grid: no made-up fire.
const COLD: Duration = Duration::from_millis(1500);

/// The desktop output, with the worker's wake pipe polled beside its X events. The cold grid ends with a
/// repaint at its deadline.
struct Wall {
    out: RootWall,
    link: Link<Option<Worker>>,
    cold_until: Option<Instant>,
}

impl app::Output for Wall {
    fn x_fd(&self) -> Option<RawFd> {
        self.out.x_fd()
    }
    fn pump(&mut self) -> Result<app::Pump, String> {
        let mut p = self.out.pump()?;
        if self.cold_until.is_some_and(|t| Instant::now() >= t) {
            self.cold_until = None;
            p.repaint = true;
        }
        Ok(p)
    }
    fn begin(&mut self) -> Result<(), String> {
        self.out.begin()
    }
    fn present(&mut self) -> Result<(), String> {
        self.out.present()
    }
    fn size(&self) -> (u32, u32) {
        self.out.size()
    }
    fn renderer_name(&self) -> String {
        self.out.renderer_name()
    }
    fn next_check(&self, now: Instant) -> Option<f64> {
        let cold = self.cold_until.map(|t| t.saturating_duration_since(now).as_secs_f64());
        app::min_timeout(self.out.next_check(now), cold)
    }
    fn source_fd(&self) -> Option<RawFd> {
        Some(self.link.fd())
    }
    fn source_events(&mut self) -> Vec<net::track::SourceEvent> {
        self.link.events()
    }
    fn source_pause(&mut self, paused: bool) {
        self.link.set_paused(paused);
    }
}

/// Uploads the base level when it changed, then draws the fire. A resize is applied at the next paint, and so is
/// a new layout: the renderer's buffers follow the sim's grid.
struct Painter<'a> {
    gl: &'a glow::Context,
    rend: Renderer,
    size: (u32, u32),
    /// the sim's layout version the renderer was built for
    ver: u64,
    start: Instant,
    pending: Option<(u32, u32)>,
}

impl<'a> Painter<'a> {
    fn new(gl: &'a glow::Context, rend: Renderer, size: (u32, u32), sim: &Sim) -> Painter<'a> {
        Painter { gl, rend, size, ver: sim.layout_version(), start: Instant::now(), pending: None }
    }
}

impl app::Paint for Painter<'_> {
    fn resize(&mut self, size: (u32, u32)) {
        self.pending = Some(size);
    }
    fn paint(&mut self, sim: &mut Sim, now: f64) -> Result<(), String> {
        let resized = self.pending.take();
        if let Some(size) = resized {
            self.size = size;
        }
        if resized.is_some() || sim.layout_version() != self.ver {
            // the old renderer's GL objects are freed first; a failed rebuild is an error that ends the run
            self.rend.delete(self.gl);
            self.rend = setup(self.gl, self.size, sim.grid(), sim)?;
            self.ver = sim.layout_version();
            // the new buffers start empty: the base goes up whole
            sim.take_base_dirty();
            self.rend.upload_base(self.gl, sim.base());
        }
        if sim.take_base_dirty() {
            self.rend.upload_base(self.gl, sim.base());
        }
        let warm = sim.heard() || self.start.elapsed() >= COLD;
        let fade = if warm { sim.fade() } else { 0.0 };
        let band = self.rend.band(sim.front());
        self.rend.draw(self.gl, &mut sim.store, now, fade, band);
        Ok(())
    }
}

/// Real-time drawing of the busy synthetic run for `secs` seconds; stats lines on stderr.
fn bench(a: &Args, secs: f64) -> Result<(), String> {
    let (w, h) = a.size;
    let fps = a.fps;
    let mut sim = Sim::new(a.seed, a.grid.0, a.grid.1, true, fps);
    steer_at_rate(a, &mut sim);
    let ctx = GlCtx::open()?;
    let gl = &ctx.gl;
    let rend = setup(gl, a.size, a.grid, &mut sim)?;
    let target = Target::new(gl, w, h)?;
    let mut out = Offscreen { gl, target, renderer: ctx.renderer.clone() };
    let mut paint = Painter::new(gl, rend, a.size, &sim);
    let opts = app::Opts { fps, stats: a.stats, until: Some(secs) };
    let t = app::run(&mut out, &mut sim, &mut paint, &opts)?;
    out.target.delete(gl);
    eprintln!("bench: {} draws, {} wakes in {:.2} s", t.draws, t.wakes, t.secs);
    Ok(())
}

