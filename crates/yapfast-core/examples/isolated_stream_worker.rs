//! Headless executable for the loopback stream integration tests.
#[cfg(all(feature = "discord", feature = "test-fixtures"))]
fn main() -> anyhow::Result<()> {
    anyhow::ensure!(std::env::var_os("YAPFAST_TEST_AUDIO").is_none());
    anyhow::ensure!(
        std::env::args().nth(1).as_deref() == Some(yapfast_core::stream_worker::ARGUMENT)
    );
    yapfast_core::silence_audio();
    yapfast_core::stream_worker::run()
}

#[cfg(not(all(feature = "discord", feature = "test-fixtures")))]
fn main() {
    panic!("Build with discord and test-fixtures");
}
