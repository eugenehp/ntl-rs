//! cargo run --example stream -- <listen port> [board ip]

use ntl::prelude::*;

fn main() -> ntl::Result<()> {
    let mut args = std::env::args().skip(1);
    let ip_port = args.next().and_then(|p| p.parse().ok()).unwrap_or(6677);
    let ip_address = args.next().unwrap_or_default();
    let mut board = NtlWifi::new(InputParams {
        ip_port,
        ip_address,
        ..Default::default()
    });
    board.prepare_session()?;
    board.start_stream(DEFAULT_BUFFER_SIZE, "")?;
    std::thread::sleep(std::time::Duration::from_secs(5));
    board.stop_stream()?;
    let d = board.descr(Preset::Default).expect("default preset");
    let data = board.get_board_data(None, Preset::Default)?;
    println!("{}: {} samples", d.name, data[d.timestamp_channel].len());
    board.release_session()
}
