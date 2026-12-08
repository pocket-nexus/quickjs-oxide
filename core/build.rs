// Build-time fingerprints for `quickjs-oxide-core`:
// 1. `OXIDE_IMAGE_FINGERPRINT` (64-bit hex): full-core source hash used by `.oxs`
//    position-independent heap snapshots (`snapshot.rs`).
// 2. `OXIDE_BC_FORMAT_FINGERPRINT` (256-bit SHA-256 hex, `E10`): narrowed semantic
//    `.oxc` bytecode image format fingerprint hashing only the OXBC wire version,
//    opcode table & instruction formats, bytecode unit schema, image wire codec,
//    `Intrinsic` ABI table, and bytecode-affecting cargo features (`f32`).
use std::{fs, path::Path};

fn fingerprint_all_sources(path: &Path, hash: &mut u64) {
    let mut entries: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            fingerprint_all_sources(&entry, hash);
        } else if entry.extension().is_some_and(|ext| ext == "rs") {
            add_fnv(
                hash,
                entry.file_name().unwrap().to_str().unwrap().as_bytes(),
            );
            add_fnv(hash, &fs::read(&entry).unwrap());
        }
    }
}

fn add_fnv(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes.iter().copied().chain([0]) {
        *hash = (*hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    }
}

/// Strips `//` and nested `/* ... */` comments (preserving string literals) and
/// collapses runs of ASCII whitespace so comment or formatting edits do not alter
/// the semantic `.oxc` bytecode format fingerprint.
fn strip_comments_and_ws(source: &str) -> Vec<u8> {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut last_ws = true;
    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            if !last_ws {
                out.push(b' ');
                last_ws = true;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if !last_ws {
                out.push(b' ');
                last_ws = true;
            }
            continue;
        }
        if bytes[i] == b'"' {
            last_ws = false;
            out.push(b'"');
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                out.push(b);
                i += 1;
                if b == b'\\' && i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                } else if b == b'"' {
                    break;
                }
            }
            continue;
        }
        if bytes[i].is_ascii_whitespace() {
            if !last_ws {
                out.push(b' ');
                last_ws = true;
            }
            i += 1;
            continue;
        }
        last_ws = false;
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn extract_macro_invocation<'a>(source: &'a str, needle: &str) -> &'a str {
    let start = source
        .find(needle)
        .unwrap_or_else(|| panic!("missing `{needle}` in runtime.rs"));
    let brace_rel = source[start..]
        .find('{')
        .unwrap_or_else(|| panic!("missing `{{` after `{needle}`"));
    let mut depth = 0usize;
    for (idx, ch) in source[start + brace_rel..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[start..start + brace_rel + idx + 1];
                }
            }
            _ => {}
        }
    }
    panic!("unclosed `{needle}` block in runtime.rs");
}

/// Pure-Rust FIPS 180-4 SHA-256 (`no_std`-friendly, zero external dependencies).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, addend) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(addend);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.into_iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn main() {
    assert_eq!(
        hex_encode(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_F32");

    // 1. Full-core fingerprint for `.oxs` heap snapshots (`ENGINE_FINGERPRINT`).
    let mut snap_hash = 0xcbf2_9ce4_8422_2325;
    add_fnv(&mut snap_hash, env!("CARGO_PKG_VERSION").as_bytes());
    if std::env::var_os("CARGO_FEATURE_F32").is_some() {
        add_fnv(&mut snap_hash, b"feature:f32");
    }
    fingerprint_all_sources(Path::new("src"), &mut snap_hash);
    println!("cargo:rustc-env=OXIDE_IMAGE_FINGERPRINT={snap_hash:016x}");

    // 2. Narrowed semantic bytecode image format fingerprint (`E10`, 32-byte SHA-256).
    let mut spec_material = Vec::new();
    spec_material.extend_from_slice(b"OXBC-FORMAT-SPEC-V5\0");
    if std::env::var_os("CARGO_FEATURE_F32").is_some() {
        spec_material.extend_from_slice(b"feature:f32=1\0");
    } else {
        spec_material.extend_from_slice(b"feature:f32=0\0");
    }
    for rel in [
        "src/bytecode/opcode.rs",
        "src/bytecode/mod.rs",
        "src/bytecode/image/wire.rs",
        "src/bytecode/image/encode.rs",
        "src/bytecode/image/decode.rs",
    ] {
        spec_material.extend_from_slice(rel.as_bytes());
        spec_material.push(0);
        let text = fs::read_to_string(rel).unwrap();
        spec_material.extend_from_slice(&strip_comments_and_ws(&text));
        spec_material.push(0);
    }
    let runtime_rs = fs::read_to_string("src/runtime.rs").unwrap();
    let intrinsics_block = extract_macro_invocation(&runtime_rs, "intrinsics!");
    spec_material.extend_from_slice(b"runtime::intrinsics\0");
    spec_material.extend_from_slice(&strip_comments_and_ws(intrinsics_block));
    spec_material.push(0);

    let bc_fp = hex_encode(&sha256(&spec_material));
    println!("cargo:rustc-env=OXIDE_BC_FORMAT_FINGERPRINT={bc_fp}");
}
