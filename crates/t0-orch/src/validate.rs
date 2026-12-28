use anyhow::{Result, bail};

/// Validates an identifier against `^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$`
/// while explicitly rejecting `..`, path separators, leading `-`, null bytes, and shell metacharacters.
pub fn validate_safe_identifier(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        bail!(
            "identifier must be 1..=64 ASCII characters (got len {})",
            bytes.len()
        );
    }
    if !bytes[0].is_ascii_alphanumeric() {
        bail!("identifier '{name}' must start with an ASCII letter or digit");
    }
    if name.contains("..") {
        bail!("identifier '{name}' must not contain '..'");
    }
    for &b in bytes {
        let ok = b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-';
        if !ok {
            bail!("identifier '{name}' contains disallowed character");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_identifier_validation_blocks_injection_and_traversal() {
        // Valid identifiers.
        for ok in ["a", "task-1", "Run_01.a", "wt.feature_2-rc1", "A0"] {
            assert!(
                validate_safe_identifier(ok).is_ok(),
                "expected '{ok}' to be valid"
            );
        }

        // Disallowed injection, traversal, flag-injection, whitespace, null byte, and length attacks.
        let long_name = "a".repeat(65);
        let bad_cases = [
            "",
            "; rm -rf /",
            "task;rm -rf /",
            "../escape",
            "foo/../bar",
            "a..b",
            "-flag",
            "--exec=sh",
            ".hidden",
            "has space",
            "a/b",
            "a\\b",
            "null\0byte",
            "$(whoami)",
            "`id`",
            "pipe|cat",
            "amp&echo",
            long_name.as_str(),
        ];
        for bad in bad_cases {
            assert!(
                validate_safe_identifier(bad).is_err(),
                "expected '{bad:?}' to be rejected"
            );
        }
    }
}
