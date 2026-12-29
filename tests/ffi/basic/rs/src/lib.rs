use sal_ffi::{SalBytes, SalBytesMut, SalBytesRef, SalStr, SalString};
use std::sync::Mutex;

#[no_mangle]
pub extern "C" fn rs_add(a: i64, b: i64) -> i64 {
    a + b
}

#[no_mangle]
pub extern "C" fn rs_scale(x: f64, k: f64) -> f64 {
    x * k
}

#[no_mangle]
pub extern "C" fn rs_not(b: bool) -> bool {
    !b
}

#[no_mangle]
pub extern "C" fn rs_len(s: SalStr<'_>) -> i64 {
    s.len() as i64
}

#[no_mangle]
pub extern "C" fn rs_greet(name: SalStr<'_>) -> SalString {
    SalString::new(&format!("hola, {}", name.to_str().unwrap()))
}

#[no_mangle]
pub extern "C" fn rs_shout(s: SalString) -> SalString {
    SalString::new(&s.to_str().unwrap().to_uppercase())
}

static KEPT: Mutex<Vec<SalString>> = Mutex::new(Vec::new());

/// Keeps the String after the call: Rust owns it until `rs_release`.
#[no_mangle]
pub extern "C" fn rs_keep(s: SalString) {
    KEPT.lock().unwrap().push(s);
}

#[no_mangle]
pub extern "C" fn rs_kept_total() -> i64 {
    KEPT.lock().unwrap().iter().map(|s| s.len() as i64).sum()
}

#[no_mangle]
pub extern "C" fn rs_release() {
    KEPT.lock().unwrap().clear();
}

#[no_mangle]
pub extern "C" fn rs_sum(b: SalBytesRef<'_>) -> i64 {
    b.as_slice().iter().map(|&x| x as i64).sum()
}

#[no_mangle]
pub extern "C" fn rs_fill(mut b: SalBytesMut<'_>, v: i64) {
    for x in b.as_mut_slice() {
        *x = v as u8;
    }
}

#[no_mangle]
pub extern "C" fn rs_bytes(n: i64) -> SalBytes {
    let v: Vec<u8> = (1..=n as u8).collect();
    SalBytes::from_slice(&v)
}

#[no_mangle]
pub extern "C" fn rs_bytes_len(b: SalBytes) -> i64 {
    b.len() as i64
}

static KEPT_BYTES: Mutex<Vec<SalBytes>> = Mutex::new(Vec::new());

#[no_mangle]
pub extern "C" fn rs_keep_bytes(b: SalBytes) {
    KEPT_BYTES.lock().unwrap().push(b);
}

#[no_mangle]
pub extern "C" fn rs_kept_bytes_sum() -> i64 {
    KEPT_BYTES.lock().unwrap().iter()
        .flat_map(|b| b.as_slice().iter())
        .map(|&x| i64::from(x)).sum()
}

#[no_mangle]
pub extern "C" fn rs_release_bytes() {
    KEPT_BYTES.lock().unwrap().clear();
}
