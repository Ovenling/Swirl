//! Resolve the private library relative to the real executable, even through wrappers.
pub fn run(symbol: &[u8]) -> i32 {
    match load(symbol) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("Swirl GUI library unavailable: {error}");
            1
        }
    }
}

fn load(symbol: &[u8]) -> Result<i32, Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let path = exe.with_file_name("libswirl_gui.so");
    let path = if exe.parent().is_some_and(|dir| dir.ends_with("bin")) {
        exe.with_file_name("../lib/libswirl_gui.so")
    } else {
        path
    };
    // SAFETY: both C entry points take no arguments and return a process status.
    // Keep the library mapped through worker and thread-local teardown.
    unsafe {
        let lib = libloading::Library::new(path)?;
        let entry = *lib.get::<extern "C" fn() -> i32>(symbol)?;
        std::mem::forget(lib);
        Ok(entry())
    }
}
