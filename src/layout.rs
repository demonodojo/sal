use std::collections::HashMap;

use crate::ast::{EnumDef, StructDef};

/// Single-field struct: same SSA/ABI as its field (zero-cost newtype).
pub fn is_transparent_struct(def: &StructDef) -> bool {
    def.fields.len() == 1
}

pub fn struct_field_index(def: &StructDef, field: &str) -> Option<usize> {
    def.fields.iter().position(|f| f.name == field)
}

pub fn llvm_struct_symbol(name: &str) -> String {
    format!("%sal.struct.{name}.ty")
}

pub fn collect_struct_defs(prog: &crate::ast::Program) -> HashMap<String, StructDef> {
    let mut m = HashMap::new();
    for item in &prog.items {
        if let crate::ast::Item::Struct(s) = item {
            m.insert(s.name.clone(), s.clone());
        }
    }
    m
}

/// Struct and frame layouts (frames lower to the same ABI as `frame_as_struct`).
pub fn collect_layout_structs(prog: &crate::ast::Program) -> HashMap<String, StructDef> {
    let mut m = collect_struct_defs(prog);
    for item in &prog.items {
        if let crate::ast::Item::Frame(f) = item {
            m.insert(f.name.clone(), crate::infer::frame_as_struct(f));
        }
    }
    m
}

pub fn collect_enum_defs(prog: &crate::ast::Program) -> HashMap<String, EnumDef> {
    let mut m = HashMap::new();
    for item in &prog.items {
        if let crate::ast::Item::Enum(e) = item {
            m.insert(e.name.clone(), e.clone());
        }
    }
    m
}

pub fn enum_variant_index(def: &EnumDef, variant: &str) -> Option<usize> {
    def.variants.iter().position(|v| v.name == variant)
}

/// Layout of an inline homogeneous aggregate. The supplied limit is the
/// target ABI's maximum addressable object size, not a language array cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedArrayLayout {
    pub len: u64,
    pub size: u64,
    pub align: u64,
    pub stride: u64,
}

/// Checked align-up and product, even for zero-sized elements/empty arrays.
/// Do not infer the element layout from its source spelling: callers must
/// supply the actual target representation (including padding).
pub fn fixed_array_layout(element_size: u64, element_align: u64, len: u64, max_object_size: u64) -> Option<FixedArrayLayout> {
    if !element_align.is_power_of_two() || element_size > max_object_size {
        return None;
    }
    let remainder = element_size % element_align;
    let padding = if remainder == 0 { 0 } else { element_align - remainder };
    let stride = element_size.checked_add(padding)?;
    if stride > max_object_size { return None; }
    let size = stride.checked_mul(len)?;
    if size > max_object_size { return None; }
    Some(FixedArrayLayout { len, size, align: element_align, stride })
}

impl FixedArrayLayout {
    /// Returns the element's byte offset only for an in-range index.
    /// A zero-sized element is still subject to the length check.
    pub fn offset(self, index: u64) -> Option<u64> {
        if index >= self.len { return None; }
        index.checked_mul(self.stride)
    }
}

#[cfg(test)]
mod fixed_array_layout_tests {
    use super::*;
    const LIMIT: u64 = i64::MAX as u64;

    #[test]
    fn contiguous_stride_alignment_and_bounds() {
        let a = fixed_array_layout(3, 4, 5, LIMIT).unwrap();
        assert_eq!((a.size, a.align, a.stride), (20, 4, 4));
        assert_eq!(a.offset(0), Some(0));
        assert_eq!(a.offset(4), Some(16));
        assert_eq!(a.offset(5), None);
    }

    #[test]
    fn empty_and_zero_sized_are_distinct() {
        let a = fixed_array_layout(8, 8, 0, LIMIT).unwrap();
        assert_eq!((a.size, a.align, a.stride), (0, 8, 8));
        assert_eq!(a.offset(0), None);
        let b = fixed_array_layout(0, 8, LIMIT, LIMIT).unwrap();
        assert_eq!(b.size, 0);
        assert_eq!(b.offset(LIMIT - 1), Some(0));
        assert_eq!(b.offset(LIMIT), None);
    }

    #[test]
    fn reject_invalid_alignment_and_overflow_without_arbitrary_length_cap() {
        assert!(fixed_array_layout(1, 0, 1, LIMIT).is_none());
        assert!(fixed_array_layout(1, 3, 1, LIMIT).is_none());
        assert!(fixed_array_layout(LIMIT, 8, 1, LIMIT).is_none());
        assert!(fixed_array_layout(8, 8, LIMIT, LIMIT).is_none());
        assert!(fixed_array_layout(u64::MAX, 2, 1, u64::MAX).is_none());
        assert!(fixed_array_layout(4, 4, 5, 19).is_none());
        assert_eq!(fixed_array_layout(1, 1, LIMIT, LIMIT).unwrap().size, LIMIT);
    }
}
