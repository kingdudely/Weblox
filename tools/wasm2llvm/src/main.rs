use std::process::ExitCode;

fn fail(msg: String) -> ExitCode {
    eprintln!("wasm2llvm: {msg}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args
        .first()
        .cloned()
        .unwrap_or_else(|| "census".to_string());
    let path = match args.get(1) {
        Some(p) => p.clone(),
        None => {
            eprintln!(
                "usage:\n  wasm2llvm census|manifest|plan <file.wasm>\n  \
                 wasm2llvm stub-host <file.wasm> [out.c]\n  \
                 wasm2llvm emit <file.wasm> <out.o> [--triple T] [--ir FILE]"
            );
            return ExitCode::from(2);
        }
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return fail(format!("cannot read {path}: {e}")),
    };

    match command.as_str() {
        "census" => match wasm2llvm::census(&bytes) {
            Ok(c) => {
                print!("{}", wasm2llvm::parse::render_census(&c));
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("{e}")),
        },
        "manifest" => match wasm2llvm::manifest(&bytes) {
            Ok(m) => {
                print!("{}", wasm2llvm::parse::render_manifest(&m));
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("{e}")),
        },
        "plan" => match wasm2llvm::parse_plan(&bytes) {
            Ok(p) => {
                print!("{}", wasm2llvm::render_plan_summary(&p));
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("{e}")),
        },
        "stub-host" => {
            match wasm2llvm::parse_plan(&bytes).and_then(|p| wasm2llvm::render_stub_host(&p)) {
                Ok(c) => match args.get(2) {
                    Some(out) => match std::fs::write(out, &c) {
                        Ok(()) => ExitCode::SUCCESS,
                        Err(e) => fail(format!("cannot write {out}: {e}")),
                    },
                    None => {
                        print!("{c}");
                        ExitCode::SUCCESS
                    }
                },
                Err(e) => fail(format!("{e}")),
            }
        }
        "emit" => emit(&bytes, &args[1..]),
        other => fail(format!(
            "unknown command {other:?} (expected census|manifest|plan|stub-host|emit)"
        )),
    }
}

#[cfg(not(any(feature = "llvm19", feature = "llvm23")))]
fn emit(_bytes: &[u8], _args: &[String]) -> ExitCode {
    fail(
        "built without LLVM emission; rebuild with --features llvm19 or --features llvm23"
            .to_string(),
    )
}

#[cfg(any(feature = "llvm19", feature = "llvm23"))]
fn emit(bytes: &[u8], args: &[String]) -> ExitCode {
    let out_obj = match args.get(1) {
        Some(p) => p.clone(),
        None => {
            eprintln!("usage: wasm2llvm emit <file.wasm> <out.o> [--triple T] [--ir FILE] [--opt-level N]");
            return ExitCode::from(2);
        }
    };
    let mut triple: Option<String> = None;
    let mut ir_path: Option<String> = None;
    let mut opt_level: u32 = 0;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--triple" => {
                i += 1;
                match args.get(i) {
                    Some(t) => triple = Some(t.clone()),
                    None => return fail("--triple needs a value".to_string()),
                }
            }
            "--opt-level" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<u32>().ok()) {
                    Some(n) if n <= 3 => opt_level = n,
                    _ => return fail("--opt-level needs a value 0..=3".to_string()),
                }
            }
            "--ir" => {
                i += 1;
                match args.get(i) {
                    Some(t) => ir_path = Some(t.clone()),
                    None => return fail("--ir needs a value".to_string()),
                }
            }
            other => return fail(format!("unknown emit flag {other:?}")),
        }
        i += 1;
    }
    let opts = wasm2llvm::emit::EmitOpts { triple, opt_level };
    match wasm2llvm::emit::emit_skeleton_file(
        bytes,
        std::path::Path::new(&out_obj),
        ir_path.as_deref().map(std::path::Path::new),
        &opts,
    ) {
        Ok(stats) => {
            print!("{stats}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!("{e}")),
    }
}
