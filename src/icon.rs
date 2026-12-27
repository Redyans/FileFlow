pub fn pixels() -> Vec<u8> {
    include_bytes!(concat!(env!("OUT_DIR"), "/window.rgba")).to_vec()
}
