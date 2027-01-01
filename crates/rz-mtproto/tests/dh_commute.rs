//! Verificação de comutatividade DH 2048-bit: (g^a)^b == (g^b)^a.

use rz_mtproto::dh::{dh_modpow, known_dh_prime};

#[test]
fn dh_is_commutative_with_real_prime() {
    let prime = known_dh_prime();
    let g = 2u32.to_be_bytes().to_vec();
    let mut a = [0u8; 256];
    a[0] = 0x42;
    a[255] = 0x77;
    let mut b = [0u8; 256];
    b[0] = 0x11;
    b[255] = 0x99;

    let g_a = dh_modpow(&g, &a, &prime).unwrap_or_else(|e| panic!("g_a: {e}"));
    let g_b = dh_modpow(&g, &b, &prime).unwrap_or_else(|e| panic!("g_b: {e}"));
    let key_client = dh_modpow(&g_a, &b, &prime).unwrap_or_else(|e| panic!("ck: {e}"));
    let key_server = dh_modpow(&g_b, &a, &prime).unwrap_or_else(|e| panic!("sk: {e}"));
    assert_eq!(
        key_client, key_server,
        "DH não é comutativo — modpow quebrado"
    );
}

#[test]
fn modpow_small_exponent() {
    let prime = known_dh_prime();
    let g = 2u32.to_be_bytes().to_vec();
    let mut a = [0u8; 256];
    a[255] = 3; // 2^3 mod p = 8
    let out = dh_modpow(&g, &a, &prime).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(out[255], 8);
    assert!(out[..255].iter().all(|b| *b == 0));
}

#[test]
fn modpow_matches_python_reference() {
    // g^a mod p com a = 0x42 00..00 77, referência: Python pow() arbitrário.
    let prime = known_dh_prime();
    let g = 2u32.to_be_bytes().to_vec();
    let mut a = [0u8; 256];
    a[0] = 0x42;
    a[255] = 0x77;
    let g_a = dh_modpow(&g, &a, &prime).unwrap_or_else(|e| panic!("{e}"));
    let expected_prefix = [
        0x4c, 0x3b, 0x4f, 0x38, 0xad, 0xba, 0x6a, 0xcc, 0x47, 0xc5, 0x08, 0xcb, 0xb1, 0x8a, 0x8f,
        0xd6,
    ];
    assert_eq!(
        &g_a[..16],
        &expected_prefix,
        "modpow diverge da referência Python"
    );
}
