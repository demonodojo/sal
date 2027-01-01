#[no_mangle]
pub extern "C" fn sal_native_ffi_answer(n: i64) -> i64 {
    n + 7
}
