use flit_testlab::TestServer;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let size: usize = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(32 * 1024 * 1024);
    let mut data = Vec::with_capacity(size);
    let mut x: u32 = 0x1234_5678;
    for _ in 0..size {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        data.push((x >> 24) as u8);
    }
    let server = TestServer::start(data).await?;
    println!(
        "flit-testlab serving {size} bytes at {}/file",
        server.base_url()
    );
    println!(
        "Try: cargo run -p flit-cli -- get {}/file?filename=sample.bin -o .",
        server.base_url()
    );
    println!("Press Ctrl+C to stop.");
    tokio::signal::ctrl_c().await?;
    drop(server);
    Ok(())
}
