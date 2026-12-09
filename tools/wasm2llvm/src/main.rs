use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "census".to_string());
    let path = args.next();
    let path = match path {
        Some(p) => p,
        None => {
            eprintln!("usage: wasm2llvm <census|manifest> <file.wasm>");
            return ExitCode::from(2);
        }
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("wasm2llvm: cannot read {path}: {e}");
            return ExitCode::from(2);
        }
    };
    let result = match command.as_str() {
        "census" => wasm2llvm::census(&bytes).map(|c| wasm2llvm::parse::render_census(&c)),
        "manifest" => wasm2llvm::manifest(&bytes).map(|m| wasm2llvm::parse::render_manifest(&m)),
        other => {
            eprintln!("wasm2llvm: unknown command {other:?} (expected census|manifest)");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("wasm2llvm: {e}");
            ExitCode::FAILURE
        }
    }
}
