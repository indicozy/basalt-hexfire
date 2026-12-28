# basalt-hexfire

hexfire is a prototype. It is not maintained: I don't plan updates, fixes or support. Feel free to fork it.

hexfire is a live wallpaper for Linux on X11, written in Rust. It shows the experts of the mixture-of-experts model that runs on your [Basalt](https://github.com/jesdga95/basalt) server. Each small hexagon is one expert. While the model answers, the busiest experts in each layer catch fire. There are three looks.

The recordings show the real wallpaper while Qwen4 35B A3B writes an answer at about 150 tokens a second.

### Core (default)

All layers form one big hexagon, with the first layer in the centre. Rings of fire grow from the centre to the edge.

![Core: rings of fire grow from the centre of one big hexagon](docs/core.gif)

### Hives: `--look hives`

Each layer is its own hexagon and fires from its own centre. The faint ring in each burst is decoration. The bright cells are the busy experts.

![Hives: forty hexagons, each firing from its own centre](docs/hives.gif)

### Tide: `--look tide`

Each layer is a pair of rows. A front runs down the screen and updates each layer when it passes.

![Tide: a front of fire runs down rows of hexagons](docs/tide.gif)

## What it does

- It draws straight into the X11 root pixmap, so it has no window.
- It asks the server which model is loaded and changes the grid to match.
- A faster answer gives faster and brighter fire with more lit experts. When many tokens go through the model together, more experts light up.
- When the model is idle, the hexagons turn grey and hexfire almost stops drawing.
- It stops drawing when the display is off, the screen is locked, a window is fullscreen or windows cover the desktop.
- If it finds no server, it shows a made-up fire.

The animation is slower than the model. At 150 tokens a second the real passes through the layers would blur together, so each ring or sweep shows the experts that were busiest since the last one.

Basalt 0.10.0 only reports which groups of experts are busy. With that version the busy areas are real, but hexfire picks the single hexagons itself. A server with the `/api/experts/live` endpoint gives the exact experts. That endpoint is in the [`web-expert-hex`](https://github.com/indicozy/basalt/tree/web-expert-hex) branch of my fork.

## Build and run

You need Rust and a GPU driver with EGL and OpenGL ES 3.0.

```sh
cargo build --release
./target/release/hexfire
```

Add `--look hives` or `--look tide` for another look. By default hexfire looks for the server at `http://127.0.0.1:8081`. Use `--server URL` for another address, or `--server off` for the made-up fire. If the server needs an API key, set `HEXFIRE_API_KEY`. `src/args.rs` lists the other options.

`contrib/hexfire.service` is an example systemd user unit for i3. It expects the program at `~/.local/bin/hexfire`, and it runs `~/.fehbg` when hexfire stops.

## Tested on

I tested it on one PC only: Fedora, i3, picom, one 2560x1440 monitor and an NVIDIA RTX 5060 Ti. It does not support Wayland.

## Cost compared with the web page

I measured this with an early version, before the three looks. While the model answers, the current looks use about 9 to 13% of one CPU core. Both versions drew the same kind of fire off screen at 2560x1440 and 30 fps.

| | hexfire | Web page |
|---|---|---|
| CPU, share of one core | 6% | 73% |
| Memory | 42 MB | 612 MB |

On a real monitor, hexfire used about 14% of the GPU while the fire burned. That includes the work of picom.

![Chart of GPU work, CPU and memory for hexfire and the web page](bench/native-vs-web.png)

## License

MIT. The drawing code is a port of the experts page for Basalt, which is also under the MIT license. See [LICENSE](LICENSE).
