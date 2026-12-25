// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

mod support;

use roomfir_core::io::java_ser::{JavaArray, JavaStream, JavaValue};

/// Minimal Java ObjectOutputStream binary builder for deterministic unit tests.
struct JavaWriter {
    buf: Vec<u8>,
}

impl JavaWriter {
    fn new() -> Self {
        Self {
            buf: vec![0xAC, 0xED, 0x00, 0x05],
        }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn utf(&mut self, s: &str) {
        self.u16(s.len() as u16);
        self.buf.extend_from_slice(s.as_bytes());
    }

    fn tc_string(&mut self, s: &str) {
        self.u8(0x74);
        self.utf(s);
    }

    fn tc_blockdata(&mut self, bytes: &[u8]) {
        self.u8(0x77);
        self.u8(bytes.len() as u8);
        self.buf.extend_from_slice(bytes);
    }

    fn tc_reference(&mut self, handle_idx: u32) {
        self.u8(0x71);
        self.u32(0x007E_0000 + handle_idx);
    }

    fn tc_classdesc(&mut self, name: &str, flags: u8, fields: &[(u8, &str, Option<&str>)]) {
        self.u8(0x72); // TC_CLASSDESC
        self.utf(name);
        self.i64(1); // serialVersionUID
        self.u8(flags);
        self.u16(fields.len() as u16);
        for &(tc, fname, ftype) in fields {
            self.u8(tc);
            self.utf(fname);
            if let Some(ft) = ftype {
                self.tc_string(ft);
            }
        }
        self.u8(0x78); // TC_ENDBLOCKDATA (classAnnotation)
        self.u8(0x70); // TC_NULL (superClass)
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

#[test]
fn parses_strings_blockdata_and_wire_references() {
    let mut w = JavaWriter::new();
    w.tc_string("REW Measurement Data File V2"); // handle 0
    w.tc_blockdata(&[0x00, 0x00, 0x00, 0x02]);
    w.tc_reference(0); // points back to handle 0

    let stream = JavaStream::parse(&w.finish()).unwrap();
    assert_eq!(stream.items.len(), 3);
    assert_eq!(
        stream.as_str(&stream.items[0]),
        Some("REW Measurement Data File V2")
    );
    assert_eq!(stream.items[1], JavaValue::BlockData(vec![0, 0, 0, 2]));
    assert_eq!(
        stream.as_str(&stream.items[2]),
        Some("REW Measurement Data File V2")
    );
}

#[test]
fn parses_primitive_float_and_double_arrays() {
    let mut w = JavaWriter::new();
    // float[]
    w.u8(0x75); // TC_ARRAY
    w.tc_classdesc("[F", 0x02, &[]);
    w.i32(3);
    w.f32(1.0);
    w.f32(-0.5);
    w.f32(0.25);

    // double[]
    w.u8(0x75); // TC_ARRAY
    w.tc_classdesc("[D", 0x02, &[]);
    w.i32(2);
    w.f64(48_000.0);
    w.f64(103.0);

    let stream = JavaStream::parse(&w.finish()).unwrap();
    assert_eq!(stream.items.len(), 2);
    assert_eq!(
        stream.as_f32_slice(&stream.items[0]),
        Some(&[1.0_f32, -0.5, 0.25][..])
    );
    assert_eq!(
        stream.as_f64_slice(&stream.items[1]),
        Some(&[48_000.0, 103.0][..])
    );
}

#[test]
fn parses_object_with_primitives_boxed_fields_enum_and_write_method_extra() {
    let mut w = JavaWriter::new();
    // Object with SC_SERIALIZABLE | SC_WRITE_METHOD (0x03)
    w.u8(0x73); // TC_OBJECT
    w.tc_classdesc(
        "roomeqwizard.MockMeas",
        0x03,
        &[
            (b'I', "sampleRate", None),
            (b'Z', "usedTimingRef", None),
            (b'L', "shortDesc", Some("Ljava/lang/String;")),
            (b'L', "splOffset", Some("Ljava/lang/Double;")),
            (b'L', "windowType", Some("Lroomeqwizard/Window$Types;")),
            (b'[', "ir", Some("[F")),
        ],
    );
    // Field values in declared order:
    w.i32(48_000);
    w.u8(0); // false
    w.tc_string("L main");
    // Boxed java.lang.Double
    w.u8(0x73);
    w.tc_classdesc("java.lang.Double", 0x02, &[(b'D', "value", None)]);
    w.f64(103.0);
    // Enum
    w.u8(0x7E); // TC_ENUM
    w.tc_classdesc("roomeqwizard.Window$Types", 0x12, &[]);
    w.tc_string("TUKEY");
    // float[]
    w.u8(0x75);
    w.tc_classdesc("[F", 0x02, &[]);
    w.i32(2);
    w.f32(0.0);
    w.f32(1.0);
    // Custom writeObject blockdata + end marker
    w.tc_blockdata(&[0xDE, 0xAD]);
    w.u8(0x78); // TC_ENDBLOCKDATA

    let stream = JavaStream::parse(&w.finish()).unwrap();
    let objs = stream.top_level_objects("roomeqwizard.MockMeas");
    assert_eq!(objs.len(), 1);
    let obj = objs[0];
    assert_eq!(
        stream
            .field(obj, "sampleRate")
            .and_then(|v| stream.as_i64(v)),
        Some(48_000)
    );
    assert_eq!(
        stream
            .field(obj, "usedTimingRef")
            .and_then(|v| stream.as_bool(v)),
        Some(false)
    );
    assert_eq!(
        stream
            .field(obj, "shortDesc")
            .and_then(|v| stream.as_str(v)),
        Some("L main")
    );
    assert_eq!(
        stream
            .field(obj, "splOffset")
            .and_then(|v| stream.as_f64(v)),
        Some(103.0)
    );
    assert_eq!(
        stream.field(obj, "windowType"),
        Some(&JavaValue::Enum {
            class_name: "roomeqwizard.Window$Types".to_string(),
            constant: "TUKEY".to_string(),
        })
    );
    assert_eq!(
        stream.field(obj, "ir").and_then(|v| stream.as_f32_slice(v)),
        Some(&[0.0_f32, 1.0][..])
    );
    assert_eq!(obj.extra, vec![JavaValue::BlockData(vec![0xDE, 0xAD])]);
}

#[test]
fn handles_self_referential_cyclic_object_without_stack_overflow() {
    let mut w = JavaWriter::new();
    w.u8(0x73); // TC_OBJECT
    // handle 0 = classdesc, handle 1 = field type string "LNode;", handle 2 = this object
    w.tc_classdesc("Node", 0x02, &[(b'L', "next", Some("LNode;"))]);
    w.tc_reference(2); // self-reference!

    let stream = JavaStream::parse(&w.finish()).unwrap();
    let objs = stream.top_level_objects("Node");
    assert_eq!(objs.len(), 1);
    let next = stream.field(objs[0], "next");
    assert!(matches!(next, Some(JavaValue::Object(o)) if o.class_name == "Node"));
}

#[test]
fn parses_superclass_inheritance_order_and_object_array() {
    let mut w = JavaWriter::new();
    // Subclass extending Base
    w.u8(0x73); // TC_OBJECT
    w.u8(0x72); // TC_CLASSDESC Sub
    w.utf("Sub");
    w.i64(2);
    w.u8(0x02);
    w.u16(1);
    w.u8(b'I');
    w.utf("subField");
    w.u8(0x78); // classAnnotation end
    // Superclass Base
    w.tc_classdesc("Base", 0x02, &[(b'I', "baseField", None)]);
    // Values MUST be read super-first, then sub!
    w.i32(111);
    w.i32(222);

    // Object array of strings
    w.u8(0x75);
    w.tc_classdesc("[Ljava/lang/String;", 0x02, &[]);
    w.i32(2);
    w.tc_string("first");
    w.tc_string("second");

    let stream = JavaStream::parse(&w.finish()).unwrap();
    let obj = stream.as_object(&stream.items[0]).unwrap();
    assert_eq!(obj.class_name, "Sub");
    assert_eq!(
        stream
            .field(obj, "baseField")
            .and_then(|v| stream.as_i64(v)),
        Some(111)
    );
    assert_eq!(
        stream.field(obj, "subField").and_then(|v| stream.as_i64(v)),
        Some(222)
    );

    match stream.as_array(&stream.items[1]).unwrap() {
        JavaArray::Object {
            class_name,
            elements,
        } => {
            assert_eq!(class_name, "[Ljava/lang/String;");
            assert_eq!(elements.len(), 2);
            assert_eq!(stream.as_str(&elements[0]), Some("first"));
            assert_eq!(stream.as_str(&elements[1]), Some("second"));
        }
        other => panic!("expected Object array, got {other:?}"),
    }
}

#[test]
fn rejects_bad_magic_and_truncated_streams_cleanly() {
    assert!(JavaStream::parse(&[]).is_err());
    assert!(JavaStream::parse(&[0x00, 0x00, 0x00, 0x05]).is_err());
    // Truncated TC_STRING
    assert!(JavaStream::parse(&[0xAC, 0xED, 0x00, 0x05, 0x74, 0x00, 0x10, b'a']).is_err());
    // Out-of-bounds handle reference
    assert!(JavaStream::parse(&[0xAC, 0xED, 0x00, 0x05, 0x71, 0x00, 0x7E, 0x00, 0x99]).is_err());
}

#[test]
fn review1_j1_nested_tc_reset_returns_err_without_panicking() {
    let mut w = JavaWriter::new();
    w.u8(0x73); // TC_OBJECT
    w.tc_classdesc("Hostile", 0x02, &[(b'L', "x", Some("Ljava/lang/Object;"))]);
    w.u8(0x79); // TC_RESET inside object field -> forbidden by spec (J1)
    w.u8(0x70); // TC_NULL
    assert!(JavaStream::parse(&w.finish()).is_err());
}

#[test]
fn review1_j2_top_level_tc_reset_preserves_earlier_handles() {
    let mut w = JavaWriter::new();
    w.tc_string("before_reset"); // epoch 0 handle 0
    w.u8(0x79); // TC_RESET -> starts epoch 1 without wiping epoch 0
    w.tc_string("after_reset"); // epoch 1 handle 0
    w.tc_reference(0); // refers to epoch 1 handle 0 ("after_reset")

    let stream = JavaStream::parse(&w.finish()).unwrap();
    assert_eq!(stream.items.len(), 3);
    assert_eq!(stream.as_str(&stream.items[0]), Some("before_reset"));
    assert_eq!(stream.as_str(&stream.items[1]), Some("after_reset"));
    assert_eq!(stream.as_str(&stream.items[2]), Some("after_reset"));
}

#[test]
fn review1_m1_oversized_object_array_rejected_before_allocation() {
    let mut w = JavaWriter::new();
    w.u8(0x75); // TC_ARRAY
    w.tc_classdesc("[Ljava/lang/Object;", 0x02, &[]);
    w.i32(0x00FF_FFFF); // 16M elements in a ~30-byte stream -> must fail immediately (M1/IO6)
    let err = JavaStream::parse(&w.finish()).unwrap_err();
    assert!(
        err.contains("bytes remain"),
        "expected pre-allocation bounds error (IO6), got: {err}"
    );
}

#[test]
fn review2_io2_io3_deep_proxy_chain_and_amplification_rejected() {
    // IO2: 1,000-deep TC_PROXYCLASSDESC superClassDesc chain must return Err (never stack overflow!).
    let mut w = JavaWriter::new();
    w.u8(0x73); // TC_OBJECT
    for _ in 0..1_000 {
        w.u8(0x7D); // TC_PROXYCLASSDESC
        w.i32(0); // 0 interfaces
        w.u8(0x78); // TC_ENDBLOCKDATA (classAnnotation)
    }
    w.u8(0x70); // TC_NULL terminator
    let err = JavaStream::parse(&w.finish()).unwrap_err();
    assert!(
        err.contains("depth"),
        "expected max depth error (IO2), got: {err}"
    );
}

#[test]
fn review1_l3_l4_modified_utf8_longstring_blockdatalong_classdesc_ref_and_ext_proto1() {
    // L3: Modified UTF-8 NUL (0xC0 0x80) and CESU-8 surrogate pair for U+1F3B5 (musical note)
    let mut w = JavaWriter::new();
    // TC_LONGSTRING containing "A\0🎵" (U+1F3B5 = UTF-16 D83C DFB5 = CESU-8 ED A0 BC ED BE B5)
    let mod_utf8: &[u8] = &[b'A', 0xC0, 0x80, 0xED, 0xA0, 0xBC, 0xED, 0xBE, 0xB5];
    w.u8(0x7C); // TC_LONGSTRING
    w.i64(mod_utf8.len() as i64);
    for &b in mod_utf8 {
        w.u8(b);
    }
    // TC_BLOCKDATALONG
    w.u8(0x7A);
    w.i32(3);
    w.u8(1);
    w.u8(2);
    w.u8(3);
    // Two objects sharing one TC_CLASSDESC via TC_REFERENCE
    w.u8(0x73); // obj 1
    w.tc_classdesc("Pair", 0x02, &[(b'I', "v", None)]); // handle 1 (after longstring handle 0)
    w.i32(10);
    w.u8(0x73); // obj 2
    w.tc_reference(1); // classdesc back-reference!
    w.i32(20);

    let stream = JavaStream::parse(&w.finish()).unwrap();
    assert_eq!(stream.as_str(&stream.items[0]), Some("A\0\u{1F3B5}"));
    assert_eq!(stream.items[1], JavaValue::BlockData(vec![1, 2, 3]));
    let pairs = stream.top_level_objects("Pair");
    assert_eq!(pairs.len(), 2);
    assert_eq!(
        stream.field(pairs[0], "v").and_then(|v| stream.as_i64(v)),
        Some(10)
    );
    assert_eq!(
        stream.field(pairs[1], "v").and_then(|v| stream.as_i64(v)),
        Some(20)
    );

    // L4/IO6: Protocol-1 SC_EXTERNALIZABLE (0x04 without SC_BLOCK_DATA 0x08) must return Err
    // even when followed by TC_ENDBLOCKDATA (0x78) which would have fooled the old code into Ok!
    let mut w2 = JavaWriter::new();
    w2.u8(0x73);
    w2.tc_classdesc("Proto1Ext", 0x04, &[]);
    w2.u8(0x78); // TC_ENDBLOCKDATA
    let err = JavaStream::parse(&w2.finish()).unwrap_err();
    assert!(
        err.contains("Protocol-1"),
        "expected Protocol-1 error (IO6), got: {err}"
    );
}

#[test]
fn review2_h1_cyclic_boxed_numeric_unboxing_returns_none_without_stack_overflow() {
    // H1: Crafted cyclic java.lang.Double / Integer / Boolean whose `value` field points back to
    // itself (or a 2-node cycle A.value -> B -> A) must return None instead of overflowing stack!
    for class_name in ["java.lang.Double", "java.lang.Integer", "java.lang.Boolean"] {
        let mut w = JavaWriter::new();
        w.u8(0x73); // TC_OBJECT A (handle 0x007e0002: classdesc=0x7e0000, field_type_str=0x7e0001, A=0x7e0002)
        w.tc_classdesc(
            class_name,
            0x02,
            &[(b'L', "value", Some("Ljava/lang/Object;"))],
        );
        // B: nested TC_OBJECT referencing the already-registered classdesc handle 0x007e0000!
        w.u8(0x73); // TC_OBJECT B (handle 0x007e0003)
        w.u8(0x71);
        w.u32(0x007e_0000); // TC_REFERENCE to classdesc
        w.u8(0x71);
        w.u32(0x007e_0002); // B.value = TC_REFERENCE -> A (forms A -> B -> A cycle!)

        let stream = JavaStream::parse(&w.finish()).expect("cyclic boxed object parses safely");
        assert_eq!(stream.items.len(), 1);
        assert_eq!(stream.as_f64(&stream.items[0]), None);
        assert_eq!(stream.as_i64(&stream.items[0]), None);
        assert_eq!(stream.as_bool(&stream.items[0]), None);
    }
}

#[test]
#[ignore = "local real-data smoke test against rs225_2.mdat (requires ROOMFIR_TEST_CORPUS)"]
fn local_rs225_2_mdat_parses_cleanly() {
    let Some(path) =
        support::corpus::find_named("local_rs225_2_mdat_parses_cleanly", "rs225_2.mdat")
    else {
        return;
    };
    let bytes = std::fs::read(&path).expect("read rs225_2.mdat");
    let stream = JavaStream::parse(&bytes).expect("parse rs225_2.mdat");
    let meas = stream.top_level_objects("roomeqwizard.MeasData");
    assert_eq!(meas.len(), 2);
    let descs: Vec<&str> = meas
        .iter()
        .filter_map(|m| stream.field(m, "shortDesc").and_then(|v| stream.as_str(v)))
        .collect();
    assert_eq!(descs, vec!["L", "R"]);
}
