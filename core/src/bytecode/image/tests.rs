use super::*;
use crate::bytecode::{NO_SPILL, Opcode, flags};

// Construct an image independently of the encoder. All of these inputs have
// a valid length and checksum, so rejection must come from the decoder or
// publication validator. The one-key table makes 0 a valid file-local key.
fn image(first: [u8; 5], sites: u32, child: Option<u32>) -> Vec<u8> {
    let mut body = Writer::default();
    body.blob(b"unit.js").unwrap();
    body.u32(1); // number of atom keys
    body.u32(1);
    body.u8(0);
    body.blob(b"name").unwrap();
    body.u32(1);
    for field in [2, 0, 0, flags::SCRIPT, 0, NO_SPILL, 0, 0] {
        body.u16(field);
    }
    body.u32(sites);
    body.u32(NONE);
    body.blob(b"").unwrap();
    body.u32(0);
    body.u32(0);
    body.blob(b"").unwrap();
    body.u32(2);
    body.0.extend(first);
    body.0.extend([Opcode::Return as u8, 1, 0, 0, 0]);
    body.u32(0);
    body.u32(u32::from(child.is_some()));
    if let Some(child) = child {
        body.u32(child);
    }
    for _ in 0..4 {
        body.u32(0);
    }

    let mut out = Writer::default();
    out.0.extend(MAGIC);
    out.u16(VERSION);
    out.u16(HEADER_SIZE);
    out.count(body.0.len()).unwrap();
    out.u64(ENGINE_FINGERPRINT);
    out.u64(wire::checksum(&body.0));
    out.0.extend(body.0);
    out.0
}

#[test]
fn rejects_invalid_relocations_and_instructions_with_valid_checksums() {
    let field = Opcode::GetField as u8;
    let valid = [field, 1, 0, 0, 0];
    assert!(ScriptImage::decode(&image(valid, 1, None)).is_ok());
    for bytes in [
        image([field, 1, 0, 0, 1], 1, None), // key outside the text table
        image([field, 1, 0, 1, 0], 2, None), // cache ID skips site zero
        image(valid, 1, Some(0)),            // cycle
        image(valid, 1, Some(u32::MAX)),     // dynamic child
        image([Opcode::NewRegExp as u8, 1, 0, 0, 0], 0, None), // missing literals
    ] {
        assert!(matches!(
            ScriptImage::decode(&bytes),
            Err(ImageError::Malformed)
        ));
    }
    for first in [
        [field, 2, 0, 0, 0],
        [Opcode::Jmp as u8, 0, 0, 0, 2],
        [Opcode::LoadConst as u8, 1, 0, 0, 0],
    ] {
        let bytes = image(first, u32::from(first[0] == field), None);
        assert!(matches!(
            ScriptImage::decode(&bytes),
            Err(ImageError::InvalidCode(_))
        ));
    }
}

fn image_with_positions(nop_count: usize, positions: &[(u32, i32, i32)]) -> Vec<u8> {
    let mut body = Writer::default();
    body.blob(b"pos.js").unwrap();
    body.u32(0); // keys
    body.u32(0); // strings
    body.u32(1); // units
    for field in [2, 0, 0, flags::SCRIPT, 0, NO_SPILL, 0, 0] {
        body.u16(field);
    }
    body.u32(0); // ic_count
    body.u32(NONE); // name_atom
    body.blob(b"").unwrap(); // debug_name
    body.u32(1); // def line
    body.u32(1); // def col
    body.blob(b"").unwrap(); // source
    body.count(nop_count + 1).unwrap();
    for _ in 0..nop_count {
        body.0.extend([Opcode::Nop as u8, 0, 0, 0, 0]);
    }
    body.0.extend([Opcode::ReturnUndefined as u8, 0, 0, 0, 0]);
    body.u32(0); // handlers
    body.u32(0); // children
    body.u32(0); // captures
    body.count(positions.len()).unwrap();
    for &(d_pc, d_line, d_col) in positions {
        body.var_u32(d_pc);
        body.signed_delta(d_line as u32);
        body.signed_delta(d_col as u32);
    }
    body.u32(0); // direct_eval_sites
    body.u32(0); // constants

    let mut out = Writer::default();
    out.0.extend(MAGIC);
    out.u16(VERSION);
    out.u16(HEADER_SIZE);
    out.count(body.0.len()).unwrap();
    out.u64(ENGINE_FINGERPRINT);
    out.u64(wire::checksum(&body.0));
    out.0.extend(body.0);
    out.0
}

#[test]
fn decodes_checkpointed_positions_and_rejects_bad_position_tables() {
    use crate::bytecode::ValidateErrorKind;

    // Duplicate pc (d_pc == 0 after entry 0) -> InvalidCode(LineTable).
    let dup = image_with_positions(4, &[(0, 0, 0), (0, 1, 0)]);
    assert!(matches!(
        ScriptImage::decode(&dup),
        Err(ImageError::InvalidCode(e)) if e.kind == ValidateErrorKind::LineTable
    ));

    // Entry pc past code.len() -> InvalidCode(LineTable).
    let oob = image_with_positions(2, &[(0, 0, 0), (5, 1, 0)]);
    assert!(matches!(
        ScriptImage::decode(&oob),
        Err(ImageError::InvalidCode(e)) if e.kind == ValidateErrorKind::LineTable
    ));

    // Large table spanning multiple checkpoints decodes and re-encodes identically.
    let deltas: Vec<(u32, i32, i32)> = (0..160)
        .map(|i| {
            if i == 0 {
                (0, 0, 0)
            } else if i % 7 == 0 {
                (2, -1, 15)
            } else if i % 3 == 0 {
                (1, 1, -4)
            } else {
                (1, 0, 5)
            }
        })
        .collect();
    let wire_bytes = image_with_positions(300, &deltas);
    let mut rt = crate::Runtime::new(crate::RuntimeOptions::default()).unwrap();
    let script = rt.load_image(&wire_bytes).unwrap();
    let reencoded = encode_script(&rt, script).unwrap();
    assert_eq!(reencoded, wire_bytes);
}
