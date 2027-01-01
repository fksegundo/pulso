//! Construtores tipados do núcleo `MTProto`.
//!
//! Eles são atalhos seguros sobre o schema dinâmico; a serialização continua
//! validada pelo `Schema`.

use crate::{Object, Value};

pub const REQ_PQ_MULTI_ID: u32 = 0xbe7e_8ef1;
pub const RES_PQ_ID: u32 = 0x0516_2463;
pub const P_Q_INNER_DATA_DC_ID: u32 = 0xa9f5_5f95;
pub const REQ_DH_PARAMS_ID: u32 = 0xd712_e4be;
pub const SERVER_DH_PARAMS_OK_ID: u32 = 0xd0e8_075c;
pub const SERVER_DH_INNER_DATA_ID: u32 = 0xb589_0dba;
pub const CLIENT_DH_INNER_DATA_ID: u32 = 0x6643_b654;
pub const SET_CLIENT_DH_PARAMS_ID: u32 = 0xf504_5f1f;
pub const DH_GEN_OK_ID: u32 = 0x3bcb_f734;
pub const DH_GEN_RETRY_ID: u32 = 0x46dc_1fb9;
pub const DH_GEN_FAIL_ID: u32 = 0xa69d_ae02;
pub const RPC_RESULT_ID: u32 = 0xf35c_6d01;
pub const RPC_ERROR_ID: u32 = 0x2144_ca19;
pub const MSG_CONTAINER_ID: u32 = 0x73f1_f8dc;
pub const MSGS_ACK_ID: u32 = 0x62d6_b459;
pub const BAD_SERVER_SALT_ID: u32 = 0xedab_447b;
pub const BAD_MSG_NOTIFICATION_ID: u32 = 0xa7ef_f811;
pub const NEW_SESSION_CREATED_ID: u32 = 0x9ec2_0908;
pub const PING_DELAY_DISCONNECT_ID: u32 = 0xf342_7b8c;
pub const PONG_ID: u32 = 0x3477_73c5;

#[must_use]
pub fn req_pq_multi(nonce: [u8; 16]) -> Object {
    Object::new("req_pq_multi").field("nonce", Value::Int128(nonce))
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn p_q_inner_data_dc(
    pq: &[u8],
    p: &[u8],
    q: &[u8],
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    new_nonce: [u8; 32],
    dc: i32,
) -> Object {
    Object::new("p_q_inner_data_dc")
        .field("pq", pq)
        .field("p", p)
        .field("q", q)
        .field("nonce", Value::Int128(nonce))
        .field("server_nonce", Value::Int128(server_nonce))
        .field("new_nonce", Value::Int256(new_nonce))
        .field("dc", dc)
}

#[must_use]
pub fn req_dh_params(
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    p: &[u8],
    q: &[u8],
    public_key_fingerprint: i64,
    encrypted_data: &[u8],
) -> Object {
    Object::new("req_DH_params")
        .field("nonce", Value::Int128(nonce))
        .field("server_nonce", Value::Int128(server_nonce))
        .field("p", p)
        .field("q", q)
        .field("public_key_fingerprint", public_key_fingerprint)
        .field("encrypted_data", encrypted_data)
}

#[must_use]
pub fn client_dh_inner_data(
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    retry_id: i64,
    g_b: &[u8],
) -> Object {
    Object::new("client_DH_inner_data")
        .field("nonce", Value::Int128(nonce))
        .field("server_nonce", Value::Int128(server_nonce))
        .field("retry_id", retry_id)
        .field("g_b", g_b)
}

#[must_use]
pub fn set_client_dh_params(
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    encrypted_data: &[u8],
) -> Object {
    Object::new("set_client_DH_params")
        .field("nonce", Value::Int128(nonce))
        .field("server_nonce", Value::Int128(server_nonce))
        .field("encrypted_data", encrypted_data)
}

#[must_use]
pub fn msgs_ack(msg_ids: Vec<i64>) -> Object {
    Object::new("msgs_ack").field(
        "msg_ids",
        msg_ids.into_iter().map(Value::Long).collect::<Vec<_>>(),
    )
}

#[must_use]
pub fn ping_delay_disconnect(ping_id: i64, disconnect_delay: i32) -> Object {
    Object::new("ping_delay_disconnect")
        .field("ping_id", ping_id)
        .field("disconnect_delay", disconnect_delay)
}

#[must_use]
pub fn invoke_with_layer(layer: i32, query: Object) -> Object {
    Object::new("invokeWithLayer")
        .field("layer", layer)
        .field("query", query)
}
