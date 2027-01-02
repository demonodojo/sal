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

/// Flattened scalar-word layout for the experimental local Array ABI.
/// A struct or nested Array occupies its words inline, not a pointer to a
/// heap object. This is intentionally distinct from repr(C) layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordAggregateLayout {
    pub words: u64,
    pub kind: WordAggregateKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordAggregateKind {
    Scalar(String),
    Array { len: u64, element: Box<WordAggregateLayout> },
    Struct { name: String, fields: Vec<WordAggregateField> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordAggregateField {
    pub name: String,
    pub offset_words: u64,
    pub layout: WordAggregateLayout,
}

/// A statically checked projection. Dynamic indices will need individual
/// dimension checks before flattening, not just a final word bounds check.
#[derive(Debug, Clone, Copy)]
pub enum WordProjection<'a> {
    Index(u64),
    Field(&'a str),
}

impl WordAggregateLayout {
    pub fn byte_size(&self) -> Option<u64> { self.words.checked_mul(8) }

    /// Walk every dimension/field before forming the final linear offset.
    pub fn project(&self, path: &[WordProjection<'_>]) -> Option<(u64, &Self)> {
        let mut current = self;
        let mut offset = 0u64;
        for step in path {
            match (&current.kind, step) {
                (WordAggregateKind::Array { len, element }, WordProjection::Index(i)) if i < len => {
                    offset = offset.checked_add(i.checked_mul(element.words)?)?;
                    current = element.as_ref();
                }
                (WordAggregateKind::Struct { fields, .. }, WordProjection::Field(name)) => {
                    let field = fields.iter().find(|f| f.name == *name)?;
                    offset = offset.checked_add(field.offset_words)?;
                    current = &field.layout;
                }
                _ => return None,
            }
        }
        Some((offset, current))
    }

    pub fn scalar_offset(&self, path: &[WordProjection<'_>]) -> Option<u64> {
        let (offset, layout) = self.project(path)?;
        if matches!(&layout.kind, WordAggregateKind::Scalar(name) if name != "String") && offset < self.words {
            Some(offset)
        } else {
            None
        }
    }
}

impl WordAggregateLayout {
    /// True even for an empty Array[String,0]: layout eligibility must
    /// not depend on a particular instance having live owner slots.
    pub fn contains_owned_string_type(&self) -> bool {
        match &self.kind {
            WordAggregateKind::Scalar(name) => name == "String",
            WordAggregateKind::Array { element, .. } => element.contains_owned_string_type(),
            WordAggregateKind::Struct { fields, .. } => fields.iter().any(|f| f.layout.contains_owned_string_type()),
        }
    }

    /// Count owned words within a contiguous initialized prefix. The
    /// prefix is in scalar words, not elements; it can end inside a struct
    /// or a nested array. No owner count is materialized per array element.
    pub fn owned_strings_in_prefix(&self, prefix: u64) -> Option<u64> {
        if prefix > self.words { return None; }
        if prefix == 0 { return Some(0); }
        match &self.kind {
            WordAggregateKind::Scalar(name) => Some(u64::from(name == "String")),
            WordAggregateKind::Array { len, element } => {
                if element.words == 0 { return Some(0); }
                let complete = prefix / element.words;
                let remainder = prefix % element.words;
                if complete > *len || (complete == *len && remainder != 0) { return None; }
                let per = element.owned_strings_in_prefix(element.words)?;
                complete.checked_mul(per)?.checked_add(element.owned_strings_in_prefix(remainder)?)
            }
            WordAggregateKind::Struct { fields, .. } => {
                let mut count = 0u64;
                for field in fields {
                    let part = prefix.saturating_sub(field.offset_words).min(field.layout.words);
                    count = count.checked_add(field.layout.owned_strings_in_prefix(part)?)?;
                }
                Some(count)
            }
        }
    }

    /// Map an ownership ordinal in construction order to a physical word
    /// offset. Large homogeneous arrays use division, not a linear scan.
    pub fn owned_string_slot(&self, ordinal: u64) -> Option<u64> {
        if ordinal >= self.owned_strings_in_prefix(self.words)? { return None; }
        match &self.kind {
            WordAggregateKind::Scalar(name) if name == "String" => Some(0),
            WordAggregateKind::Scalar(_) => None,
            WordAggregateKind::Array { element, .. } => {
                let per = element.owned_strings_in_prefix(element.words)?;
                if per == 0 { return None; }
                (ordinal / per).checked_mul(element.words)?
                    .checked_add(element.owned_string_slot(ordinal % per)?)
            }
            WordAggregateKind::Struct { fields, .. } => {
                let mut remaining = ordinal;
                for field in fields {
                    let count = field.layout.owned_strings_in_prefix(field.layout.words)?;
                    if remaining < count {
                        return field.offset_words.checked_add(field.layout.owned_string_slot(remaining)?);
                    }
                    remaining -= count;
                }
                None
            }
        }
    }

    /// Roll back initialized owners in reverse construction order. This
    /// is for a contiguous prefix with no moved-out holes, not arbitrary
    /// live-slot tracking or the final source-level Drop policy.
    pub fn rollback_owned_strings(&self, prefix: u64) -> Option<impl Iterator<Item = u64> + '_> {
        let count = self.owned_strings_in_prefix(prefix)?;
        Some((0..count).rev().map(move |i| self.owned_string_slot(i).expect("validated ownership layout")))
    }
}

/// Compute a checked, recursive scalar-word layout. Do not expand an array
/// into N individual layout records. Reject unresolved generics, references,
/// custom Drop, cycles, unknown types, and repr(C), whose ABI is different.
/// The caller provides the target object-size limit in bytes.
pub fn word_aggregate_layout(
    ty: &crate::ast::Type,
    structs: &HashMap<String, StructDef>,
    max_object_size: u64,
) -> Option<WordAggregateLayout> {
    word_aggregate_layout_mode(ty, structs, max_object_size, false)
}

/// Separate opt-in layout for owned String words. The experimental dense
/// source path uses only rank-one String; other owner layouts stay gated.
pub fn owned_word_aggregate_layout(
    ty: &crate::ast::Type,
    structs: &HashMap<String, StructDef>,
    max_object_size: u64,
) -> Option<WordAggregateLayout> {
    word_aggregate_layout_mode(ty, structs, max_object_size, true)
}

fn word_aggregate_layout_mode(
    ty: &crate::ast::Type,
    structs: &HashMap<String, StructDef>,
    max_object_size: u64,
    allow_strings: bool,
) -> Option<WordAggregateLayout> {
    use crate::ast::{FixedArrayLength, Type};
    fn rec(ty: &Type, structs: &HashMap<String, StructDef>, limit: u64, visiting: &mut Vec<String>, allow_strings: bool)
        -> Option<WordAggregateLayout> {
        let max_words = limit / 8;
        match ty {
            Type::Named { name, args, .. } if args.is_empty() => {
                if matches!(name.as_str(), "Int" | "Float" | "Bool" | "Symbol")
                    || (allow_strings && name == "String") {
                    return (max_words >= 1).then(|| WordAggregateLayout {
                        words: 1, kind: WordAggregateKind::Scalar(name.clone())
                    });
                }
                let def = structs.get(name)?;
                if def.layout_c || def.has_drop() || !def.type_params.is_empty()
                    || !def.lifetimes.is_empty() || visiting.contains(name) {
                    return None;
                }
                visiting.push(name.clone());
                let result = (|| {
                    let mut words = 0u64;
                    let mut fields = Vec::with_capacity(def.fields.len());
                    for f in &def.fields {
                        if fields.iter().any(|old: &WordAggregateField| old.name == f.name) {
                            return None;
                        }
                        let layout = rec(&f.ty, structs, limit, visiting, allow_strings)?;
                        let offset_words = words;
                        words = words.checked_add(layout.words)?;
                        if words > max_words { return None; }
                        fields.push(WordAggregateField { name: f.name.clone(), offset_words, layout });
                    }
                    Some(WordAggregateLayout {
                        words, kind: WordAggregateKind::Struct { name: name.clone(), fields }
                    })
                })();
                visiting.pop();
                result
            }
            Type::Array(a) => {
                let FixedArrayLength::Literal(len) = &a.length else { return None; };
                if *len > i64::MAX as u64 { return None; }
                let element = rec(&a.element, structs, limit, visiting, allow_strings)?;
                let checked = fixed_array_layout(element.byte_size()?, 8, *len, limit)?;
                Some(WordAggregateLayout { words: checked.size / 8,
                    kind: WordAggregateKind::Array { len: *len, element: Box::new(element) } })
            }
            _ => None,
        }
    }
    rec(ty, structs, max_object_size.min(i64::MAX as u64), &mut Vec::new(), allow_strings)
}

#[cfg(test)]
mod word_aggregate_tests {
    use super::*;
    use crate::ast::Item;
    use crate::parser::parse_with_array_types;

    #[test]
    fn nested_arrays_and_structs_are_inline_and_project_each_dimension() {
        let p = parse_with_array_types("struct Point\n    x: Float\n    y: Float\nstruct Scene\n    points: Array[Array[Point, 3], 2]\n    visible: Bool\n", &[]).unwrap();
        let defs = collect_struct_defs(&p);
        let Item::Struct(scene) = &p.items[1] else { panic!("Scene") };
        let a = word_aggregate_layout(&scene.fields[0].ty, &defs, i64::MAX as u64).unwrap();
        assert_eq!(a.words, 12);
        assert_eq!(a.byte_size(), Some(96));
        use WordProjection::{Index, Field};
        assert_eq!(a.scalar_offset(&[Index(1), Index(2), Field("y")]), Some(11));
        assert_eq!(a.scalar_offset(&[Index(0), Index(3), Field("x")]), None);
        assert_eq!(a.scalar_offset(&[Index(2), Index(0), Field("x")]), None);
        assert_eq!(a.scalar_offset(&[Index(1), Index(2)]), None);
        assert_eq!(a.scalar_offset(&[Index(1), Index(2), Field("missing")]), None);
        assert!(word_aggregate_layout(&scene.fields[0].ty, &defs, 95).is_none());
    }

    #[test]
    fn refuse_owned_cycles_and_unresolved_lengths_even_when_empty() {
        let p = parse_with_array_types("struct Owned\n    text: String\nstruct Cycle\n    next: Cycle\nstruct Example\n    a: Array[Owned, 0]\n    b: Array[Cycle, 1]\n    c: Array[Int, N]\n    d: Array[Array[Int, 2], 0]\n    e: Array[Array[Int, 2], 9223372036854775807]\n", &["N".into()]).unwrap();
        let defs = collect_struct_defs(&p);
        let Item::Struct(ex) = &p.items[2] else { panic!("Example") };
        for i in [0, 1, 2, 4] {
            assert!(word_aggregate_layout(&ex.fields[i].ty, &defs, i64::MAX as u64).is_none());
        }
        let empty = word_aggregate_layout(&ex.fields[3].ty, &defs, i64::MAX as u64).unwrap();
        assert_eq!(empty.words, 0);
        assert_eq!(empty.scalar_offset(&[WordProjection::Index(0), WordProjection::Index(0)]), None);
    }
}

#[cfg(test)]
mod owned_word_layout_tests {
    use super::*;
    use crate::ast::Item;
    use crate::parser::parse_with_array_types;

    #[test]
    fn mixed_owned_layout_prefix_and_reverse_rollback() {
        let p = parse_with_array_types("struct Entry\n    a: String\n    id: Int\n    b: String\nstruct Test\n    data: Array[Entry, 3]\n", &[]).unwrap();
        let defs = collect_struct_defs(&p);
        let Item::Struct(t) = &p.items[1] else { panic!("Test") };
        let ty = &t.fields[0].ty;
        assert!(word_aggregate_layout(ty, &defs, 72).is_none());
        let layout = owned_word_aggregate_layout(ty, &defs, 72).unwrap();
        assert_eq!(layout.words, 9);
        assert!(layout.contains_owned_string_type());
        assert_eq!(layout.owned_strings_in_prefix(5), Some(3));
        assert_eq!(layout.rollback_owned_strings(5).unwrap().collect::<Vec<_>>(), vec![3, 2, 0]);
        assert_eq!(layout.rollback_owned_strings(9).unwrap().collect::<Vec<_>>(), vec![8, 6, 5, 3, 2, 0]);
        assert_eq!(layout.owned_strings_in_prefix(10), None);
        assert_eq!(layout.owned_string_slot(6), None);
        assert_eq!(layout.scalar_offset(&[WordProjection::Index(0), WordProjection::Field("a")]), None);
        assert_eq!(layout.scalar_offset(&[WordProjection::Index(0), WordProjection::Field("id")]), Some(1));
    }

    #[test]
    fn huge_and_empty_owned_arrays_keep_compact_layouts() {
        use crate::parser::parse_fixed_array_type;
        let to_ty = |source| {
            let a = parse_fixed_array_type(source).unwrap();
            crate::ast::Type::Array(crate::ast::FixedArrayTemplate {
                element: a.element, length: crate::ast::FixedArrayLength::Literal(a.length), span: a.span,
            })
        };
        let defs = HashMap::new();
        let ty = to_ty("Array[String, 1000000000]");
        let l = owned_word_aggregate_layout(&ty, &defs, 8000000000).unwrap();
        assert_eq!(l.owned_string_slot(999999999), Some(999999999));
        assert_eq!(l.rollback_owned_strings(1000000000).unwrap().next(), Some(999999999));
        let z = owned_word_aggregate_layout(&to_ty("Array[String, 0]"), &defs, 8).unwrap();
        assert!(z.contains_owned_string_type());
        assert_eq!(z.owned_strings_in_prefix(0), Some(0));
        assert_eq!(z.rollback_owned_strings(0).unwrap().next(), None);
    }
}
