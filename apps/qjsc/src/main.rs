//! Offline compiler for one classic script. No guest code runs here.

use quickjs_oxide::engine::api::declare_thread_stack;
use quickjs_oxide::engine::api::image::{
    DebugInfoMode, compile_script_image_rust, compile_script_image_with_debug,
};
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
usage: qjsc [options] [-o app.oxc] app.js
  -o, --output FILE   defaults to the input with extension .oxc
      --rust          emit a Rust static image (default app.oxc.rs)
      --strip-source  omit function text but keep locations
  -s, --strip-debug   omit both function text and locations
  -h, --help          show this help
  -v, --version       show the compiler version";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("qjsc: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut output = None;
    let mut input = None;
    let mut debug = DebugInfoMode::Full;
    let mut positional = false;
    let mut rust = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" if !positional => positional = true,
            "-h" | "--help" if !positional => {
                println!("{USAGE}");
                return Ok(());
            }
            "-v" | "--version" if !positional => {
                println!("qjsc {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-o" | "--output" if !positional => {
                let path = args.next().ok_or("missing output path")?;
                if output.replace(PathBuf::from(path)).is_some() {
                    return Err("expected one output path".into());
                }
            }
            "--rust" if !positional => rust = true,
            "-s" | "--strip-debug" if !positional => debug = DebugInfoMode::StripDebug,
            "--strip-source" if !positional => debug = DebugInfoMode::StripSource,
            _ if !positional && arg.starts_with('-') => {
                return Err(format!("unknown option {arg}"));
            }
            _ if input.is_some() => return Err("expected one classic script".into()),
            _ => input = Some(arg),
        }
    }
    let input = input.ok_or(USAGE)?;
    let output = output.unwrap_or_else(|| {
        PathBuf::from(&input).with_extension(if rust { "oxc.rs" } else { "oxc" })
    });
    let source = fs::read(&input).map_err(|e| format!("{input}: {e}"))?;
    if let Ok(out) = output.canonicalize()
        && fs::canonicalize(&input).is_ok_and(|path| path == out)
    {
        return Err("input and output must be different files".into());
    }

    // Match qjs's parser stack reservation and tell the front end about it.
    let stack = if cfg!(debug_assertions) { 256 } else { 32 } << 20;
    let image = std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || {
            declare_thread_stack(stack);
            if rust {
                compile_script_image_rust(&source, &input, debug).map(String::into_bytes)
            } else {
                compile_script_image_with_debug(&source, &input, debug)
            }
            .map_err(|e| format!("{input}: {e}"))
        })
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "compiler thread panicked")??;
    // Publish only a complete artifact. Replacing a directory entry also
    // avoids truncating an input aliased through a hard link.
    let mut temp = output.as_os_str().to_owned();
    temp.push(format!(".{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&temp).map_err(|e| format!("{}: {e}", output.display()))?;
    let result = std::io::Write::write_all(&mut file, &image);
    drop(file);
    if let Err(error) = result.and_then(|()| fs::rename(&temp, &output)) {
        let _ = fs::remove_file(temp);
        return Err(format!("{}: {error}", output.display()));
    }
    Ok(())
}
