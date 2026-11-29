use super::*;

// Exercise Darwin's exact packed layout independent of the host volume's filename encoding.
#[test]
fn packed_names_are_raw_bytes_and_bad_offsets_are_rejected() {
    let mut record = vec![0u8; size_of::<Entry>() + 4];
    let length = record.len() as u32;
    let name_ref = offset_of!(Entry, name);
    let data = size_of::<Entry>();
    record[..4].copy_from_slice(&length.to_ne_bytes());
    record[4..8].copy_from_slice(&ATTRIBUTES.to_ne_bytes());
    record[name_ref..name_ref + 4].copy_from_slice(&((data - name_ref) as i32).to_ne_bytes());
    record[name_ref + 4..name_ref + 8].copy_from_slice(&3u32.to_ne_bytes());
    record[offset_of!(Entry, kind)..data].copy_from_slice(&VREG.to_ne_bytes());
    record[data..data + 3].copy_from_slice(b"x\xff\0");

    let mut names = Vec::new();
    unpack(&record, 1, &mut |name, _| names.push(name.to_owned())).unwrap();
    assert_eq!(names[0].as_bytes(), b"x\xff");

    record[name_ref..name_ref + 4].copy_from_slice(&(-1i32).to_ne_bytes());
    assert_eq!(
        unpack(&record, 1, &mut |_, _| {}).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    record[4..8].copy_from_slice(&libc::ATTR_CMN_NAME.to_ne_bytes());
    assert_eq!(
        unpack(&record, 1, &mut |_, _| {}).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
}
