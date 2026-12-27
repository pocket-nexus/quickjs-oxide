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
        image([Opcode::ALL.len() as u8, 0, 0, 0, 0], 0, None), // first unassigned tag
        image([field, 1, 0, 0, 1], 1, None),                   // key outside the text table
        image([field, 1, 0, 1, 0], 2, None),                   // cache ID skips site zero
        image(valid, 1, Some(0)),                              // cycle
        image(valid, 1, Some(u32::MAX)),                       // dynamic child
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
