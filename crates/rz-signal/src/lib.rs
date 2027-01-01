//! Implementação do Signal Protocol no perfil usado pelo `WhatsApp`:
//! `X3DH` clássico (curve25519), `Double Ratchet` e sender keys de grupo.
//!
//! Escrita para o Rustzap a partir da especificação pública da Signal e do
//! comportamento observado nas implementações de referência (whatsapp-rust,
//! MIT; whatsmeow, MPL — usados apenas como leitura de conformidade).
//!
//! Sans-io: nenhuma rede, relógio ou armazenamento aqui dentro.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
pub mod crypto;
mod error;
mod keys;
mod sender;
mod session;
mod wire;

pub use error::{Result, SignalError};
pub use keys::{
    agreement, decode_public, is_canonical_public_key, public_key, tagged_key, xeddsa_sign,
    xeddsa_verify, KeyPair,
};
pub use sender::{SenderKeyRecord, SenderKeyState};
pub use session::{
    Chain, DecryptOutcome, PendingPreKey, SessionRecord, SessionState, SkippedKey,
    MAX_ARCHIVED_SESSIONS, MAX_RECEIVER_CHAINS, MAX_SKIPPED, PEER_FUTURE_LIMIT, SELF_FUTURE_LIMIT,
};
pub use wire::{PreKeySignalMessage, SenderKeyDistribution, SenderKeyMessage, SignalMessage};

/// Preenche bytes com aleatoriedade do sistema operacional.
pub(crate) fn random_bytes(out: &mut [u8]) {
    // sem entropia do SO não há criptografia possível — abortar é a única
    // resposta segura; getrandom falha apenas em kernels quebrados
    #[allow(clippy::expect_used)]
    getrandom::fill(out).expect("aleatoriedade do SO indisponível");
}

#[cfg(test)]
mod tests {
    // testes podem panicar — unwrap/expect são a forma idiomática de falhar
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    struct Party {
        identity: KeyPair,
        registration: u32,
        signed_pre_key: KeyPair,
        signed_pre_key_id: u32,
        one_time_pre_key: KeyPair,
        one_time_pre_key_id: u32,
    }

    impl Party {
        fn new(registration: u32) -> Self {
            Self {
                identity: KeyPair::generate(),
                registration,
                signed_pre_key: KeyPair::generate(),
                signed_pre_key_id: 7,
                one_time_pre_key: KeyPair::generate(),
                one_time_pre_key_id: 9,
            }
        }

        fn spk_signature(&self) -> [u8; 64] {
            let mut randomness = [0u8; 64];
            crate::random_bytes(&mut randomness);
            xeddsa_sign(
                &self.identity.private,
                &tagged_key(&self.signed_pre_key.public),
                &randomness,
            )
        }
    }

    /// Alice inicia para Bob; Bob responde; conversa bidirecional.
    #[test]
    fn x3dh_mais_ratchet_bidirecional() {
        let alice = Party::new(100);
        let bob = Party::new(200);

        let base_key = KeyPair::generate();
        let mut alice_session = SessionState::initialize_initiator(
            &alice.identity,
            alice.registration,
            bob.identity.public,
            bob.registration,
            bob.signed_pre_key.public,
            bob.signed_pre_key_id,
            &bob.spk_signature(),
            Some((bob.one_time_pre_key_id, bob.one_time_pre_key.public)),
            &base_key,
        )
        .unwrap();

        // Alice envia a primeira mensagem — deve ser pkmsg.
        let (wire, is_prekey) = alice_session.encrypt(b"oi bob").unwrap();
        assert!(is_prekey);

        // Bob recebe: cria sessão a partir do envelope.
        let mut bob_record = SessionRecord::default();
        let outcome = SessionState::decrypt_pre_key(
            &mut bob_record,
            &wire,
            &bob.identity,
            bob.registration,
            &bob.signed_pre_key,
            Some(&bob.one_time_pre_key),
        )
        .unwrap();
        assert_eq!(outcome.plaintext, b"oi bob");
        assert_eq!(outcome.consumed_prekey_id, Some(bob.one_time_pre_key_id));

        // Bob responde (não é prekey).
        let bob_session = bob_record.current.as_mut().unwrap();
        let (wire2, is_prekey2) = bob_session.encrypt(b"oi alice").unwrap();
        assert!(!is_prekey2);

        // Alice descriptografa a resposta — limpa o prekey pendente.
        let plain2 = alice_session.decrypt(&wire2).unwrap();
        assert_eq!(plain2, b"oi alice");
        assert!(alice_session.pending_pre_key.is_none());

        // Troca várias mensagens nos dois sentidos.
        for i in 0..20 {
            let msg = format!("mensagem {i}");
            if i % 2 == 0 {
                let (w, _) = alice_session.encrypt(msg.as_bytes()).unwrap();
                let p = bob_record.current.as_mut().unwrap().decrypt(&w).unwrap();
                assert_eq!(p, msg.as_bytes());
            } else {
                let (w, _) = bob_record
                    .current
                    .as_mut()
                    .unwrap()
                    .encrypt(msg.as_bytes())
                    .unwrap();
                let p = alice_session.decrypt(&w).unwrap();
                assert_eq!(p, msg.as_bytes());
            }
        }
    }

    #[test]
    fn mensagens_fora_de_ordem_mesma_cadeia() {
        let alice = Party::new(100);
        let bob = Party::new(200);
        let base_key = KeyPair::generate();
        let mut alice_session = SessionState::initialize_initiator(
            &alice.identity,
            alice.registration,
            bob.identity.public,
            bob.registration,
            bob.signed_pre_key.public,
            bob.signed_pre_key_id,
            &bob.spk_signature(),
            None,
            &base_key,
        )
        .unwrap();
        let (wire, _) = alice_session.encrypt(b"setup").unwrap();
        let mut bob_record = SessionRecord::default();
        SessionState::decrypt_pre_key(
            &mut bob_record,
            &wire,
            &bob.identity,
            bob.registration,
            &bob.signed_pre_key,
            None,
        )
        .unwrap();

        // Alice envia 3 mensagens antes de qualquer resposta.
        let (w1, _) = alice_session.encrypt(b"m1").unwrap();
        let (w2, _) = alice_session.encrypt(b"m2").unwrap();
        let (w3, _) = alice_session.encrypt(b"m3").unwrap();

        // Chegam fora de ordem: 3, 1, 2 — todas pelo caminho de prekey,
        // como acontece de verdade (o envelope é pkmsg até Bob responder).
        let mut decrypt = |wire: &[u8]| {
            SessionState::decrypt_pre_key(
                &mut bob_record,
                wire,
                &bob.identity,
                bob.registration,
                &bob.signed_pre_key,
                None,
            )
            .unwrap()
            .plaintext
        };
        assert_eq!(decrypt(&w3), b"m3");
        assert_eq!(decrypt(&w1), b"m1");
        assert_eq!(decrypt(&w2), b"m2");
        // Repetida é rejeitada.
        let dup = SessionState::decrypt_pre_key(
            &mut bob_record,
            &w2,
            &bob.identity,
            bob.registration,
            &bob.signed_pre_key,
            None,
        );
        assert!(matches!(dup, Err(SignalError::Duplicate)));
    }

    #[test]
    fn adulteracao_falha_mac() {
        let alice = Party::new(100);
        let bob = Party::new(200);
        let base_key = KeyPair::generate();
        let mut alice_session = SessionState::initialize_initiator(
            &alice.identity,
            alice.registration,
            bob.identity.public,
            bob.registration,
            bob.signed_pre_key.public,
            bob.signed_pre_key_id,
            &bob.spk_signature(),
            None,
            &base_key,
        )
        .unwrap();
        let (mut wire, _) = alice_session.encrypt(b"setup").unwrap();
        // corrompe o ciphertext
        let n = wire.len();
        wire[n - 20] ^= 0xFF;

        let mut bob_record = SessionRecord::default();
        let result = SessionState::decrypt_pre_key(
            &mut bob_record,
            &wire,
            &bob.identity,
            bob.registration,
            &bob.signed_pre_key,
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn persistencia_de_sessao_roundtrip() {
        let alice = Party::new(100);
        let bob = Party::new(200);
        let base_key = KeyPair::generate();
        let mut alice_session = SessionState::initialize_initiator(
            &alice.identity,
            alice.registration,
            bob.identity.public,
            bob.registration,
            bob.signed_pre_key.public,
            bob.signed_pre_key_id,
            &bob.spk_signature(),
            Some((bob.one_time_pre_key_id, bob.one_time_pre_key.public)),
            &base_key,
        )
        .unwrap();
        alice_session.encrypt(b"teste").unwrap();

        let mut record = SessionRecord::default();
        record.install(alice_session);
        let bytes = record.encode();
        let restored = SessionRecord::decode(&bytes).unwrap();
        assert!(restored.current.is_some());
        let rc = restored.current.unwrap();
        assert_eq!(rc.remote_identity, bob.identity.public);
        assert!(rc.pending_pre_key.is_some());
    }
}
