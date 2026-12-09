// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

//! Password hashing - argon2, bcrypt, scrypt

// `#[allow]` is required here: clippy::wildcard_imports is evaluated before
// rustc checks lint expectations, so `#[expect]` is always reported unfulfilled.
#![expect(
    clippy::allow_attributes,
    reason = "clippy evaluates wildcard_imports before lint-expectation checks"
)]
// ring_func! generates pub extern fn items whose doc comments are dropped by expansion.
#![expect(
    missing_docs,
    reason = "ring_func! discards doc comments on its generated pub items"
)]
// Verifier parse failures are reported on stderr;
// this module has no logger and stderr is the framework's diagnostic sink.

use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
// ring_func! expands to code that calls the crate's free functions; glob keeps every helper in scope.
#[allow(
    clippy::wildcard_imports,
    reason = "ring_func! expansions require all ring-lang-rs helpers in scope"
)]
use ring_lang_rs::*;
use scrypt::phc::PasswordHash as ScryptPasswordHash;

/// Report a stored-hash problem on stderr without ever failing.
///
/// `eprintln!` panics when the stderr write fails, which would turn
/// the verifiers' documented 0 answer into a Ring error. The write
/// result is ignored instead: a lost diagnostic is better than a
/// failed login check.
fn log_verify_failure(message: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// Hash a password with bcrypt, rejecting over-long input.
///
/// The bcrypt key material is 72 bytes including the terminating
/// NUL byte, so the longest password that fits is 71 bytes. The
/// non-truncating crate functions reject passwords of 72 bytes
/// or more with `BcryptError::Truncation` instead of silently
/// hashing only a prefix. Hashing and verification both go
/// through these helpers so the boundary is identical on both
/// sides: a password that cannot be hashed can never verify.
fn bcrypt_hash_with_cost(password: &str, cost: u32) -> bcrypt::BcryptResult<String> {
    bcrypt::non_truncating_hash(password, cost)
}

/// Verify a password against a bcrypt hash with the same
/// 71-byte limit as [`bcrypt_hash_with_cost`].
fn bcrypt_verify(password: &str, hash: &str) -> bcrypt::BcryptResult<bool> {
    bcrypt::non_truncating_verify(password, hash)
}

/// bolt_hash_argon2(password) → string — hash with argon2id, return PHC string
bolt_func!(bolt_hash_argon2, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);

    let password = ring_get_string!(p, 1);
    let argon2 = Argon2::default();

    match argon2.hash_password(password.as_bytes()) {
        Ok(hash) => ring_ret_string!(p, &hash.to_string()),
        Err(_) => {
            ring_error!(p, "argon2 hashing failed");
        }
    }
});

/// bolt_verify_argon2(password, hash) → number (0/1)
bolt_func!(bolt_verify_argon2, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let password = ring_get_string!(p, 1);
    let hash_str = ring_get_string!(p, 2);

    // A malformed stored hash and a wrong password
    // both answer 0, but only the parse failure is logged so operators
    // can tell data corruption from failed logins.
    let ok = match PasswordHash::new(hash_str) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(e) => {
            log_verify_failure(&format!(
                "[bolt] verify_argon2: stored hash failed to parse: {e}"
            ));
            false
        }
    };

    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_hash_bcrypt(password) → string — hash with bcrypt (default cost)
bolt_func!(bolt_hash_bcrypt, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);

    let password = ring_get_string!(p, 1);

    match bcrypt_hash_with_cost(password, bcrypt::DEFAULT_COST) {
        Ok(hash) => ring_ret_string!(p, &hash),
        Err(bcrypt::BcryptError::Truncation(_)) => {
            ring_error!(p, "bcrypt: password must be at most 71 bytes");
        }
        Err(_) => {
            ring_error!(p, "bcrypt hashing failed");
        }
    }
});

/// bolt_verify_bcrypt(password, hash) → number (0/1)
bolt_func!(bolt_verify_bcrypt, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let password = ring_get_string!(p, 1);
    let hash_str = ring_get_string!(p, 2);

    // Verification uses the same non-truncating boundary as
    // hashing: a password of 72 bytes or more must fail, not
    // verify against a hash of its truncated prefix.
    // Truncation is a plain failed login (it fires before any bcrypt
    // work), so it answers 0 silently; only stored-hash problems
    // (malformed hash, disallowed cost) are logged, so operators can
    // tell data corruption from failed logins.
    let ok = match bcrypt_verify(password, hash_str) {
        Ok(matches) => matches,
        Err(bcrypt::BcryptError::Truncation(_)) => false,
        Err(e) => {
            log_verify_failure(&format!("[bolt] verify_bcrypt: verify error: {e}"));
            false
        }
    };
    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});

/// bolt_hash_scrypt(password) → string — hash with scrypt
bolt_func!(bolt_hash_scrypt, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);

    let password = ring_get_string!(p, 1);
    let scrypt = scrypt::Scrypt::default();

    match scrypt.hash_password(password.as_bytes()) {
        Ok(hash) => ring_ret_string!(p, &hash.to_string()),
        Err(_) => {
            ring_error!(p, "scrypt hashing failed");
        }
    }
});

/// bolt_verify_scrypt(password, hash) → number (0/1)
bolt_func!(bolt_verify_scrypt, |p| {
    ring_check_paracount!(p, 2);
    ring_check_string!(p, 1);
    ring_check_string!(p, 2);

    let password = ring_get_string!(p, 1);
    let hash_str = ring_get_string!(p, 2);

    let scrypt = scrypt::Scrypt::default();
    // Log parse failures distinctly from wrong
    // passwords (both answer 0).
    let ok = match ScryptPasswordHash::new(hash_str) {
        Ok(parsed) => scrypt.verify_password(password.as_bytes(), &parsed).is_ok(),
        Err(e) => {
            log_verify_failure(&format!(
                "[bolt] verify_scrypt: stored hash failed to parse: {e}"
            ));
            false
        }
    };

    ring_ret_number!(p, if ok { 1.0 } else { 0.0 });
});
#[cfg(test)]
mod tests {
    use super::{bcrypt_hash_with_cost, bcrypt_verify};

    // Lowest accepted cost keeps the boundary tests fast; the
    // length boundary does not depend on cost.
    const TEST_COST: u32 = 4;

    #[test]
    fn test_bcrypt_71_byte_password_hashes_and_verifies() {
        // 71 bytes is the longest password that fits: the 72-byte
        // bcrypt key material also carries the terminating NUL.
        let password = "a".repeat(71);
        let hash = bcrypt_hash_with_cost(&password, TEST_COST).expect("71 bytes must hash");
        assert!(bcrypt_verify(&password, &hash).expect("71 bytes must verify"));
        assert!(!bcrypt_verify(&"b".repeat(71), &hash).expect("wrong password still checks"));
    }

    #[test]
    fn test_bcrypt_72_byte_password_is_rejected() {
        // Exactly 72 bytes already exceeds the usable limit, so
        // hashing errors and verification fails instead of
        // matching a truncated prefix.
        let password = "a".repeat(72);
        assert!(
            matches!(
                bcrypt_hash_with_cost(&password, TEST_COST),
                Err(bcrypt::BcryptError::Truncation(73))
            ),
            "72-byte password must be rejected when hashing"
        );

        let hash = bcrypt_hash_with_cost(&"a".repeat(71), TEST_COST).expect("71 bytes must hash");
        assert!(
            matches!(
                bcrypt_verify(&password, &hash),
                Err(bcrypt::BcryptError::Truncation(73))
            ),
            "72-byte password must be rejected when verifying"
        );
    }

    #[test]
    fn test_bcrypt_longer_password_is_rejected() {
        let password = "a".repeat(73);
        assert!(
            matches!(
                bcrypt_hash_with_cost(&password, TEST_COST),
                Err(bcrypt::BcryptError::Truncation(74))
            ),
            "73-byte password must be rejected when hashing"
        );

        let hash = bcrypt_hash_with_cost(&"a".repeat(71), TEST_COST).expect("71 bytes must hash");
        assert!(
            matches!(
                bcrypt_verify(&password, &hash),
                Err(bcrypt::BcryptError::Truncation(74))
            ),
            "73-byte password must be rejected when verifying"
        );
    }

    #[test]
    fn test_bcrypt_limit_counts_bytes_not_chars() {
        // The limit is on encoded bytes: 36 two-byte characters
        // are 72 bytes and are rejected, while 71 bytes of
        // multibyte text still hash.
        let at_limit = format!("{}a", "é".repeat(35));
        assert_eq!(at_limit.len(), 71);
        assert!(
            bcrypt_hash_with_cost(&at_limit, TEST_COST).is_ok(),
            "71 bytes of multibyte text must hash"
        );

        let over_limit = "é".repeat(36);
        assert_eq!(over_limit.len(), 72);
        assert!(
            matches!(
                bcrypt_hash_with_cost(&over_limit, TEST_COST),
                Err(bcrypt::BcryptError::Truncation(73))
            ),
            "72 bytes of multibyte text must be rejected"
        );
    }
}
