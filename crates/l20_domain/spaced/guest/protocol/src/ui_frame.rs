pub fn advance(received: u32, total: u32, offset: u32, len: usize) -> Option<u32> {
    if offset != received || !(1..=65536).contains(&len) {
        return None;
    }
    received
        .checked_add(u32::try_from(len).ok()?)
        .filter(|&end| end <= total)
}


#[test]
fn contiguous_chunks() {
    assert_eq!(advance(0, 5, 0, 3), Some(3));
    assert_eq!(advance(3, 5, 3, 2), Some(5));
    assert_eq!(advance(3, 5, 2, 2), None);
    assert_eq!(advance(3, 5, 3, 3), None);
}