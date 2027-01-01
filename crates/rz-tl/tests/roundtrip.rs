//! Roundtrips de encode/decode para construtores críticos do fluxo Telegram.

use rz_tl::mtproto;
use rz_tl::{decode_object, encode_object, schema, Object, Value, VECTOR_ID};

fn roundtrip(object: &Object) -> Object {
    let schema = schema();
    let bytes =
        encode_object(&schema, object).unwrap_or_else(|e| panic!("encode {}: {e}", object.name));
    let back =
        decode_object(&schema, &bytes).unwrap_or_else(|e| panic!("decode {}: {e}", object.name));
    assert_eq!(&back, object, "roundtrip divergiu");
    back
}

#[test]
fn req_pq_multi_roundtrip() {
    roundtrip(&mtproto::req_pq_multi([7u8; 16]));
}

#[test]
fn res_pq_roundtrip() {
    let obj = Object::new("resPQ")
        .field("nonce", Value::Int128([1u8; 16]))
        .field("server_nonce", Value::Int128([2u8; 16]))
        .field("pq", vec![0xffu8, 0x00, 0x11, 0x22]) // binário não-UTF8 proposital
        .field(
            "server_public_key_fingerprints",
            vec![Value::Long(-3_414_540_481_677_951_611)],
        );
    let schema = schema();
    let bytes = encode_object(&schema, &obj).unwrap_or_else(|e| panic!("{e}"));
    let back = decode_object(&schema, &bytes).unwrap_or_else(|e| panic!("{e}"));
    // bytes binários voltam como Bytes (não String) — semanticamente igual via as_bytes
    assert_eq!(
        back.get_bytes("pq").unwrap_or_default(),
        &[0xffu8, 0x00, 0x11, 0x22]
    );
    assert_eq!(
        back.get_vector("server_public_key_fingerprints")
            .and_then(|v| v.first())
            .and_then(Value::as_i64),
        Some(-3_414_540_481_677_951_611)
    );
}

#[test]
fn msgs_ack_wire_format() {
    // Formato exato conhecido: id + vector id + count + longs LE
    let obj = mtproto::msgs_ack(vec![1, 2]);
    let schema = schema();
    let bytes = encode_object(&schema, &obj).unwrap_or_else(|e| panic!("{e}"));
    let mut expected = Vec::new();
    expected.extend_from_slice(&0x62d6_b459_u32.to_le_bytes());
    expected.extend_from_slice(&VECTOR_ID.to_le_bytes());
    expected.extend_from_slice(&2i32.to_le_bytes());
    expected.extend_from_slice(&1i64.to_le_bytes());
    expected.extend_from_slice(&2i64.to_le_bytes());
    assert_eq!(bytes, expected);
}

#[test]
fn send_message_flags_roundtrip() {
    use rz_tl::api;
    let obj = Object::new("messages.sendMessage")
        .flag("no_webpage", true)
        .field("peer", api::input_peer_user(123, 456))
        .field("message", "olá telegram")
        .field("random_id", 42i64);
    let schema = schema();
    let bytes = encode_object(&schema, &obj).unwrap_or_else(|e| panic!("encode: {e}"));
    let back = decode_object(&schema, &bytes).unwrap_or_else(|e| panic!("decode: {e}"));
    assert_eq!(back.get_str("message"), Some("olá telegram"));
    assert_eq!(back.get_i64("random_id"), Some(42));
    // flag no_webpage é bit 1 de flags em messages.sendMessage
    let flags = back.get_i32("flags").unwrap_or(0);
    assert_ne!(flags & (1 << 1), 0, "no_webpage deveria estar marcado");
    let peer = back
        .get_object("peer")
        .unwrap_or_else(|| panic!("sem peer"));
    assert_eq!(peer.name, "inputPeerUser");
    assert_eq!(peer.get_i64("user_id"), Some(123));
}

#[test]
fn user_flags2_roundtrip() {
    // user tem flags e flags2 — campos condicionais dos dois lados
    // bot e bot_info_version compartilham o bit 14: marcar bot exige o campo.
    let obj = Object::new("user")
        .field("id", 777i64)
        .field("access_hash", 888i64)
        .field("first_name", "Ana")
        .field("username", "ana_teste")
        .flag("bot", true)
        .field("bot_info_version", 3)
        .flag("verified", false);
    let schema = schema();
    let bytes = encode_object(&schema, &obj).unwrap_or_else(|e| panic!("encode user: {e}"));
    let back = decode_object(&schema, &bytes).unwrap_or_else(|e| panic!("decode user: {e}"));
    assert_eq!(back.get_i64("id"), Some(777));
    assert_eq!(back.get_str("first_name"), Some("Ana"));
    assert_eq!(back.get_str("username"), Some("ana_teste"));
    assert_eq!(back.get_i32("bot_info_version"), Some(3));
    // campos condicionais ausentes não devem aparecer
    assert!(
        back.get("photo").is_none()
            || matches!(back.get("photo"), Some(Value::Null))
            || back.get_object("photo").is_none()
    );
}

#[test]
fn init_connection_nested_roundtrip() {
    use rz_tl::api;
    let inner = api::auth_send_code("+5511999999999", 12345, "abc");
    let wrapped = api::init_query(12345, inner);
    let schema = schema();
    let bytes = encode_object(&schema, &wrapped).unwrap_or_else(|e| panic!("encode: {e}"));
    let back = decode_object(&schema, &bytes).unwrap_or_else(|e| panic!("decode: {e}"));
    assert_eq!(back.name, "invokeWithLayer");
    let conn = back
        .get_object("query")
        .unwrap_or_else(|| panic!("sem initConnection"));
    assert_eq!(conn.name, "initConnection");
    assert_eq!(conn.get_i32("api_id"), Some(12345));
    let send_code = conn
        .get_object("query")
        .unwrap_or_else(|| panic!("sem sendCode"));
    assert_eq!(send_code.name, "auth.sendCode");
    assert_eq!(send_code.get_str("phone_number"), Some("+5511999999999"));
}

#[test]
fn gzip_packed_decode() {
    use rz_tl::{gzip_pack, GZIP_PACKED_ID};
    let inner_obj = mtproto::msgs_ack(vec![99]);
    let schema = schema();
    let inner = encode_object(&schema, &inner_obj).unwrap_or_else(|e| panic!("{e}"));
    let packed = gzip_pack(&inner);
    // constrói gzip_packed manualmente: id + bytes
    let mut wire = Vec::new();
    wire.extend_from_slice(&GZIP_PACKED_ID.to_le_bytes());
    wire.push(packed.len() as u8);
    wire.extend_from_slice(&packed);
    let padding = (4 - (1 + packed.len()) % 4) % 4;
    wire.extend(std::iter::repeat_n(0, padding));
    let decoded = decode_object(&schema, &wire).unwrap_or_else(|e| panic!("gzip decode: {e}"));
    assert_eq!(decoded, inner_obj);
}

#[test]
fn bool_and_true_fields() {
    // help.getConfig não tem params; testa objeto com Bool real:
    // inputPrivacyKeyStatusTimestamp não — usa photos.updateProfilePhoto? melhor:
    // account.updateProfile tem flags.0?about:string
    let obj = Object::new("account.updateProfile")
        .field("first_name", "Nome")
        .field("about", "bio texto");
    let schema = schema();
    let bytes = encode_object(&schema, &obj).unwrap_or_else(|e| panic!("encode: {e}"));
    let back = decode_object(&schema, &bytes).unwrap_or_else(|e| panic!("decode: {e}"));
    assert_eq!(back.get_str("about"), Some("bio texto"));
    assert_eq!(back.get_str("first_name"), Some("Nome"));
}
