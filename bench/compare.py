#!/usr/bin/env python3
"""Native hexfire against the Basalt page's own drawing code in headless Chrome: same grid, size and frame rate.
Usage: compare.py HEXFIRE_BINARY WEB_JS_DIR OUT.json   (runs each side twice, about 90 s in all)"""
import json, os, shutil, signal, subprocess, sys, tempfile, time

SECS, FPS, PORT = 10, 30, 8977
HERE = os.path.dirname(os.path.abspath(__file__))
TICK = os.sysconf("SC_CLK_TCK")
binary, webjs, out = sys.argv[1:4]


def procs():
    r = {}
    for p in filter(str.isdigit, os.listdir("/proc")):
        try:
            f = open(f"/proc/{p}/stat").read()
            r[int(p)] = (f[f.index("(") + 1:f.rindex(")")], f[f.rindex(")") + 2:].split())
        except OSError:
            pass
    return r


def cpu(pids):
    ps = procs()
    return sum((int(ps[p][1][11]) + int(ps[p][1][12])) / TICK for p in pids if p in ps)


def pss_mb(pids):
    t = 0
    for p in pids:
        try:
            t += sum(int(l.split()[1]) for l in open(f"/proc/{p}/smaps_rollup") if l.startswith("Pss:"))
        except OSError:
            pass
    return t / 1024


def gpu():
    v = subprocess.run(["nvidia-smi", "-i", "0", "--query-gpu=utilization.gpu,clocks.gr,power.draw,memory.used",
                        "--format=csv,noheader,nounits"], capture_output=True, text=True).stdout.split(",")
    return [float(x) for x in v]


def sample(pids):
    # CPU first, with nothing else asking the driver: polling nvidia-smi slows the frames and inflates CPU time.
    c0, t0 = cpu(pids), time.time()
    time.sleep(SECS / 2)
    pct = 100 * (cpu(pids) - c0) / (time.time() - t0)
    g, t0 = [], time.time()
    while time.time() - t0 < SECS / 2:
        g.append(gpu())
        time.sleep(0.2)
    m = [sum(c) / len(g) for c in zip(*g)]
    return {"gpu_util": m[0], "gpu_mhz": m[1], "gpu_work": sum(a[0] * a[1] for a in g) / len(g) / 100, "gpu_w": m[2],
            "vram_mb": m[3], "cpu_pct": pct, "ram_mb": pss_mb(pids), "procs": len(pids)}


def native():
    log = tempfile.TemporaryFile("w+")
    p = subprocess.Popen([binary, "--server", "off", "--no-pause", "--busy", "--fps", str(FPS), "--stats", "2"], stderr=log)
    try:
        time.sleep(3)
        r = sample([p.pid])
    finally:
        p.send_signal(signal.SIGTERM)
        p.wait(5)
    log.seek(0)
    d = [float(w.split("=")[1]) for l in log for w in l.split() if w.startswith("draws_s=")]
    r["draws_s"] = sum(d[1:]) / max(1, len(d) - 1)
    return r


def ab(*a):
    return subprocess.run(["agent-browser", *a], capture_output=True, text=True,
                          env={**os.environ, "AGENT_BROWSER_SESSION": "hexfirecmp"}).stdout


def web(url):
    before = set(procs())
    flags = "--use-angle=vulkan,--enable-features=Vulkan,--ignore-gpu-blocklist,--enable-gpu"
    try:
        ab("--args", flags, "open", "about:blank")
        ab("set", "viewport", "2560", "1440")
        ab("open", url)
        time.sleep(3)
        pids = [p for p, (n, _) in procs().items() if p not in before and "chrom" in n.lower()]
        info = lambda: json.loads(json.loads(ab("eval", "JSON.stringify(info())")))
        a = info()
        r = sample(pids)
        b = info()
    finally:
        ab("close")
    r["draws_s"] = 1000 * (b["draws"] - a["draws"]) / (b["t"] - a["t"])
    r["page"] = [b["W"], b["H"], b["dpr"]]
    return r


with tempfile.TemporaryDirectory() as d:
    shutil.copy(f"{HERE}/web/index.html", d)
    for f in ("experts-gl.js", "experts-live.js", "experts.js"):
        shutil.copy(f"{webjs}/{f}", d)
    srv = subprocess.Popen([sys.executable, "-m", "http.server", str(PORT), "--bind", "127.0.0.1", "-d", d],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        url = f"http://127.0.0.1:{PORT}/index.html?fps={FPS}"
        res = {"idle": [sample([])], "native": [], "web": []}
        for _ in range(2):
            res["native"].append(native())
            time.sleep(2)
            res["web"].append(web(url))
            time.sleep(2)
        res["idle"].append(sample([]))
    finally:
        srv.terminate()
json.dump(res, open(out, "w"), indent=1)
for k, v in res.items():
    for r in v:
        print(k, {a: round(b, 1) if isinstance(b, float) else b for a, b in r.items()})
