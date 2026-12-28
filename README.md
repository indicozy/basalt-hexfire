# basalt-hexfire

hexfire is a prototype. It is not maintained: I don't plan updates, fixes or support. Feel free to fork it.

hexfire is a live wallpaper for Linux on X11, written in Rust. It shows the experts of the mixture-of-experts model that runs on your [Basalt](https://github.com/jesdga95/basalt) server. Each hexagon is one expert, and it burns while the model answers.

![The wallpaper while Qwen4 35B A3B writes an answer](docs/fire.jpg)

## What it does

- It draws straight into the X11 root pixmap, so it has no window.
- It asks the server which model is loaded and changes the grid to match.
- When the model is idle, the hexagons turn grey and hexfire almost stops drawing.
- It stops drawing when the display is off, the screen is locked, a window is fullscreen or windows cover the desktop.
- If it finds no server, it shows a made-up fire.

Basalt 0.10.0 only reports which groups of experts are busy. With that version the busy areas are real, but hexfire picks the single hexagons itself. A server with the `/api/experts/live` endpoint gives the exact experts. That endpoint is in the [`web-expert-hex`](https://github.com/indicozy/basalt/tree/web-expert-hex) branch of my fork.

## Build and run

You need Rust and a GPU driver with EGL and OpenGL ES 3.0.

```sh
cargo build --release
./target/release/hexfire
```

By default hexfire looks for the server at `http://127.0.0.1:8081`. Use `--server URL` for another address, or `--server off` for the made-up fire. If the server needs an API key, set `HEXFIRE_API_KEY`. `src/args.rs` lists the other options.

`contrib/hexfire.service` is an example systemd user unit for i3. It expects the program at `~/.local/bin/hexfire`, and it runs `~/.fehbg` when hexfire stops.

## Tested on

I tested it on one PC only: Fedora, i3, picom, one 2560x1440 monitor and an NVIDIA RTX 5060 Ti. It does not support Wayland.

## Cost compared with the web page

Both versions drew the same kind of fire off screen at 2560x1440 and 30 fps.

| | hexfire | Web page |
|---|---|---|
| CPU, share of one core | 6% | 73% |
| Memory | 42 MB | 612 MB |

On a real monitor, hexfire used about 14% of the GPU while the fire burned. That includes the work of picom.

![Chart of GPU work, CPU and memory for hexfire and the web page](bench/native-vs-web.png)

## License

MIT. The drawing code is a port of the experts page for Basalt, which is also under the MIT license. See [LICENSE](LICENSE).
