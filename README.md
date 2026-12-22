# ntl

Rust driver for the **NTL WiFi** EEG board, which speaks the OpenBCI WiFi Shield
protocol (board id 50): SSDP discovery (falling back
to `192.168.4.1`), `GET /board`, `POST /tcp` with the same JSON, a TCP server
the board connects back to, `~4` then `d` on prepare, `POST /command` for
`config_board`, `GET /stream/start|stop`, and 33-byte Cyton packages decoded
with the same EEG / accelerometer / analog scaling. Plain `std` networking:
no HTTP or async dependency.

```rust
use ntl::prelude::*;

fn main() -> ntl::Result<()> {
    // ip_address empty: found by SSDP. ip_port: where this host listens for data.
    let params = InputParams { ip_port: 6677, ..Default::default() };
    let mut board = NtlWifi::new(params);
    board.prepare_session()?;
    board.start_stream(DEFAULT_BUFFER_SIZE, "")?;
    std::thread::sleep(std::time::Duration::from_secs(1));
    let data = board.get_board_data(None, Preset::Default)?;
    board.release_session()?;
    Ok(())
}
```

The API is one `Board` trait: `prepare_session`, `start_stream`,
`get_board_data` / `get_current_board_data`, `insert_marker`, `stop_stream`,
`release_session`. Data comes back as one `Vec<f64>` per row of the board
descriptor (`descr`).

Streamers: pass `file://<path>:w`,
`streaming_board://<multicast ip>:<port>` or `plotjuggler_udp://<ip>:<port>` to
`start_stream`, or add and remove them with `add_streamer` / `delete_streamer`.

With the `rlsl-013` feature, `lsl://<name>:<group>` streams a preset to a Lab
Streaming Layer outlet (through [`rlsl`](https://crates.io/crates/rlsl), re-exported
as `ntl::rlsl`). `rlsl` is GPL-3.0, so a build with that feature is GPL-3.0.

MIT licensed.
