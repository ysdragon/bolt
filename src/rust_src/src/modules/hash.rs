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
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};
// ring_func! expands to code that calls the crate's free functions; glob keeps every helper in scope.
#[allow(
    clippy::wildcard_imports,
    reason = "ring_func! expansions require all ring-lang-rs helpers in scope"
)]
use ring_lang_rs::*;
use scrypt::password_hash::{PasswordHasher as ScryptHasher, PasswordVerifier as ScryptVerifier};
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

/// bolt_hash_argon2(password) → string — hash with argon2id, return PHC string
bolt_func!(bolt_hash_argon2, |p| {
    ring_check_paracount!(p, 1);
    ring_check_string!(p, 1);

    let password = ring_get_string!(p, 1);
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();

    match argon2.hash_password(password.as_bytes(), &salt) {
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

    match bcrypt::non_truncating_hash(password, bcrypt::DEFAULT_COST) {
        Ok(hash) => ring_ret_string!(p, &hash),
        Err(bcrypt::BcryptError::Truncation(_)) => {
            ring_error!(p, "bcrypt: password exceeds 72 byte limit");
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

    // non_truncating_verify matches non_truncating_hash - a
    // >72-byte password must fail, not verify against its 72-byte prefix.
    // Truncation is a plain failed login (it fires before any bcrypt
    // work), so it answers 0 silently; only stored-hash problems
    // (malformed hash, disallowed cost) are logged, so operators can
    // tell data corruption from failed logins.
    let ok = match bcrypt::non_truncating_verify(password, hash_str) {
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
