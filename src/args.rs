//! Command line: the wallpaper (the default), and the offscreen --screenshot and --bench modes.

use crate::scene::Scene;

pub const DEFAULT_SERVER: &str = "http://127.0.0.1:8081";

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// The desktop wallpaper: the root background, drawn until another program takes it.
    Wallpaper,
    /// Offscreen frame at `at` seconds of the synthetic run, written as a PNG.
    Screenshot { file: String, at: f64 },
    /// Real-time offscreen drawing for `secs` seconds, with a stats line at the end.
    Bench { secs: f64 },
}

/// When the wallpaper uses ARGB covers (a 32-bit pixmap for the cover layer).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArgbCovers {
    Probe,
    Never,
    Always,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub mode: Mode,
    pub seed: u64,
    pub fps: f64,
    /// layers, experts per layer
    pub grid: (u32, u32),
    /// width, height in pixels (offscreen modes only; the wallpaper uses the root's size)
    pub size: (u32, u32),
    pub busy: bool,
    /// seconds between stats lines (bench and wallpaper)
    pub stats: Option<f64>,
    /// the status server URL; None for `--server off`. Stored only for now.
    pub server: Option<String>,
    /// keep drawing while the screen is locked or the session is idle. Stored only for now.
    pub no_pause: bool,
    /// the window class that counts as the lock screen (default i3lock)
    pub lock_class: String,
    pub argb_covers: ArgbCovers,
    /// offscreen modes: show a model answering at this many tokens a second, not the made-up run
    pub rate: Option<f64>,
    pub scene: Scene,
}

const USAGE: &str = "usage: hexfire [--look core|tide|hives] [--server URL|off] [--no-pause] [--lock-class CLASS] [--argb-covers probe|never|always] \
[--busy] [--stats SECONDS] [--seed N] [--grid LxE] [--fps N]\n       hexfire --screenshot FILE --at SECONDS [--look NAME] [--size WxH] [--seed N] [--busy] \
[--grid LxE] [--fps N] [--rate TOKENS_S]\n       hexfire --bench SECONDS [--look NAME] [--stats SECONDS] [--size WxH] [--seed N] [--busy] \
[--grid LxE] [--fps N] [--rate TOKENS_S]";

pub fn parse(argv: &[String]) -> Result<Args, String> {
    let mut seed = 1u64;
    let mut fps = 30.0f64;
    let mut grid = (32u32, 224u32);
    let mut size: Option<(u32, u32)> = None;
    let mut busy = false;
    let mut scene = Scene::Core;
    let mut rate = None;
    let mut stats = None;
    let mut screenshot: Option<String> = None;
    let mut at: Option<f64> = None;
    let mut bench: Option<f64> = None;
    let mut server = Some(DEFAULT_SERVER.to_string());
    let mut no_pause = false;
    let mut lock_class = "i3lock".to_string();
    let mut argb_covers = ArgbCovers::Probe;
    let mut wall_only: Option<&str> = None;

    let mut it = argv.iter();
    while let Some(flag) = it.next() {
        let mut value = |name: &str| -> Result<String, String> {
            it.next().cloned().ok_or_else(|| format!("{name} needs a value"))
        };
        match flag.as_str() {
            "--seed" => seed = value("--seed")?.parse().map_err(|_| "--seed needs an integer".to_string())?,
            "--fps" => fps = positive(&value("--fps")?, "--fps")?,
            "--grid" => grid = pair(&value("--grid")?, "--grid")?,
            "--size" => size = Some(pair(&value("--size")?, "--size")?),
            "--busy" => busy = true,
            "--screenshot" => screenshot = Some(value("--screenshot")?),
            "--at" => at = Some(non_negative(&value("--at")?, "--at")?),
            "--bench" => bench = Some(positive(&value("--bench")?, "--bench")?),
            "--look" => {
                scene = match value("--look")?.as_str() {
                    "tide" => Scene::Tide,
                    "hives" => Scene::Hives,
                    "core" => Scene::Core,
                    v => return Err(format!("--look needs core, tide or hives, got {v}")),
                }
            }
            "--rate" => rate = Some(positive(&value("--rate")?, "--rate")?),
            "--stats" => stats = Some(positive(&value("--stats")?, "--stats")?),
            "--server" => {
                wall_only.get_or_insert("--server");
                server = server_url(&value("--server")?)?;
            }
            "--no-pause" => {
                wall_only.get_or_insert("--no-pause");
                no_pause = true;
            }
            "--lock-class" => {
                wall_only.get_or_insert("--lock-class");
                let v = value("--lock-class")?;
                if v.is_empty() {
                    return Err("--lock-class needs a window class".into());
                }
                lock_class = v;
            }
            "--argb-covers" => {
                wall_only.get_or_insert("--argb-covers");
                argb_covers = match value("--argb-covers")?.as_str() {
                    "probe" => ArgbCovers::Probe,
                    "never" => ArgbCovers::Never,
                    "always" => ArgbCovers::Always,
                    v => return Err(format!("--argb-covers needs probe, never or always, got {v}")),
                };
            }
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }

    let mode = match (screenshot, at, bench) {
        (Some(file), Some(at), None) => Mode::Screenshot { file, at },
        (Some(_), None, _) => return Err(format!("--screenshot needs --at SECONDS\n{USAGE}")),
        (None, Some(_), _) => return Err(format!("--at only goes with --screenshot\n{USAGE}")),
        (None, None, Some(secs)) => Mode::Bench { secs },
        (Some(_), Some(_), Some(_)) => return Err(format!("pick one of --screenshot and --bench\n{USAGE}")),
        (None, None, None) => Mode::Wallpaper,
    };
    let offscreen = !matches!(mode, Mode::Wallpaper);
    if let Some(flag) = wall_only {
        if offscreen {
            return Err(format!("{flag} only goes with the wallpaper\n{USAGE}"));
        }
    }
    if size.is_some() && !offscreen {
        return Err(format!("--size only goes with --screenshot or --bench\n{USAGE}"));
    }
    if rate.is_some() && !offscreen {
        return Err(format!("--rate only goes with --screenshot or --bench\n{USAGE}"));
    }
    let size = size.unwrap_or((2560, 1440));
    Ok(Args { mode, seed, fps, grid, size, busy, stats, server, no_pause, lock_class, argb_covers, rate, scene })
}

/// "off" is None; otherwise an http or https URL.
fn server_url(s: &str) -> Result<Option<String>, String> {
    if s == "off" {
        return Ok(None);
    }
    if s.starts_with("http://") || s.starts_with("https://") {
        return Ok(Some(s.to_string()));
    }
    Err(format!("--server needs URL or off, got {s}"))
}

fn positive(s: &str, name: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => Err(format!("{name} needs a positive number, got {s}")),
    }
}

fn non_negative(s: &str, name: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(v),
        _ => Err(format!("{name} needs a number of seconds >= 0, got {s}")),
    }
}

/// "AxB" with both parts positive integers.
fn pair(s: &str, name: &str) -> Result<(u32, u32), String> {
    let bad = || format!("{name} needs AxB with positive integers, got {s}");
    let (a, b) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let a: u32 = a.parse().map_err(|_| bad())?;
    let b: u32 = b.parse().map_err(|_| bad())?;
    if a == 0 || b == 0 {
        return Err(bad());
    }
    Ok((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn look_names() {
        assert_eq!(parse(&args("")).unwrap().scene, Scene::Core);
        for (name, scene) in [("tide", Scene::Tide), ("hives", Scene::Hives), ("core", Scene::Core)] {
            assert_eq!(parse(&args(&format!("--look {name}"))).unwrap().scene, scene);
        }
    }

    #[test]
    fn no_mode_is_the_wallpaper() {
        let a = parse(&args("")).unwrap();
        assert_eq!(a.mode, Mode::Wallpaper);
        assert_eq!((a.seed, a.fps, a.grid, a.size, a.busy), (1, 30.0, (32, 224), (2560, 1440), false));
        assert_eq!(a.stats, None);
        assert_eq!(a.server.as_deref(), Some(DEFAULT_SERVER));
        assert!(!a.no_pause);
        assert_eq!(a.lock_class, "i3lock");
        assert_eq!(a.argb_covers, ArgbCovers::Probe);
    }

    #[test]
    fn wallpaper_flags() {
        let a = parse(&args("--server off --no-pause --lock-class xsecure --argb-covers never --busy --stats 2")).unwrap();
        assert_eq!(a.mode, Mode::Wallpaper);
        assert_eq!(a.server, None);
        assert!(a.no_pause);
        assert_eq!(a.lock_class, "xsecure");
        assert_eq!(a.argb_covers, ArgbCovers::Never);
        assert!(a.busy);
        assert_eq!(a.stats, Some(2.0));
        let b = parse(&args("--server http://10.0.0.2:9000 --argb-covers always")).unwrap();
        assert_eq!(b.server.as_deref(), Some("http://10.0.0.2:9000"));
        assert_eq!(b.argb_covers, ArgbCovers::Always);
    }

    #[test]
    fn screenshot_defaults() {
        let a = parse(&args("--screenshot a.png --at 3")).unwrap();
        assert_eq!(a.mode, Mode::Screenshot { file: "a.png".into(), at: 3.0 });
        assert_eq!((a.seed, a.fps, a.grid, a.size, a.busy), (1, 30.0, (32, 224), (2560, 1440), false));
        assert_eq!(a.stats, None);
    }

    #[test]
    fn all_flags() {
        let a = parse(&args("--screenshot x.png --at 0 --seed 7 --busy --size 800x600 --grid 40x256 --fps 60"))
            .unwrap();
        assert_eq!(a.seed, 7);
        assert!(a.busy);
        assert_eq!(a.size, (800, 600));
        assert_eq!(a.grid, (40, 256));
        assert_eq!(a.fps, 60.0);
    }

    #[test]
    fn bench_with_stats() {
        let a = parse(&args("--bench 10 --stats 2")).unwrap();
        assert_eq!(a.mode, Mode::Bench { secs: 10.0 });
        assert_eq!(a.stats, Some(2.0));
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            "--screenshot a.png",
            "--at 3",
            "--bench 0",
            "--bench 5 --screenshot a.png --at 1",
            "--window",
            "--bench 5 --server off",
            "--bench 5 --no-pause",
            "--bench 5 --argb-covers never",
            "--rate 60",
            "--look waves",
            "--look",
            "--bench 5 --rate 0",
            "--server ftp://x",
            "--server",
            "--lock-class",
            "--argb-covers maybe",
            "--size 800x600",
            "--size 0x10",
            "--size 10",
            "--grid 4x",
            "--seed -1",
            "--fps nan",
            "--screenshot a.png --at -1",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }
}
