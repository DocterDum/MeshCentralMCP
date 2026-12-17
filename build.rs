// Expose the target triple, so the updater can pick this platform's release binary.
fn main() {
    println!(
        "cargo:rustc-env=TARGET={}",
        std::env::var("TARGET").expect("cargo sets TARGET")
    );
}
