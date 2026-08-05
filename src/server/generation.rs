use std::sync::Arc;

use crate::api::schema::ErrorBody;

/// Opaque identity for one running server instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerGeneration(Arc<str>);

impl ServerGeneration {
    pub(crate) fn new() -> Self {
        Self(Arc::from(uuid::Uuid::new_v4().hyphenated().to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn is_canonical(value: &str) -> bool {
        uuid::Uuid::parse_str(value).is_ok_and(|parsed| parsed.hyphenated().to_string() == value)
    }
}

pub(crate) fn validate_required_generation(
    expected: Option<&str>,
    current: &ServerGeneration,
) -> Result<(), ErrorBody> {
    let expected = expected.ok_or_else(|| ErrorBody {
        code: "generation_required".into(),
        message: "expected_generation is required for a generation-guarded request".into(),
    })?;
    if !ServerGeneration::is_canonical(expected) {
        return Err(ErrorBody {
            code: "invalid_generation".into(),
            message: "expected_generation must be a canonical generation identity".into(),
        });
    }
    if expected != current.as_str() {
        return Err(ErrorBody {
            code: "generation_mismatch".into(),
            message: "expected server generation does not match the current server".into(),
        });
    }
    Ok(())
}

pub(crate) fn validate_optional_generation(
    expected: Option<&str>,
    current: &ServerGeneration,
) -> Result<(), ErrorBody> {
    match expected {
        Some(expected) => validate_required_generation(Some(expected), current),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_is_canonical_and_unique() {
        let first = ServerGeneration::new();
        let second = ServerGeneration::new();

        assert!(ServerGeneration::is_canonical(first.as_str()));
        assert_ne!(first, second);
    }

    #[test]
    fn generation_errors_are_cleanly_classified() {
        let current = ServerGeneration::new();

        assert_eq!(
            validate_required_generation(None, &current)
                .unwrap_err()
                .code,
            "generation_required"
        );
        assert_eq!(
            validate_required_generation(Some("not-a-generation"), &current)
                .unwrap_err()
                .code,
            "invalid_generation"
        );
        assert_eq!(
            validate_required_generation(Some(ServerGeneration::new().as_str()), &current)
                .unwrap_err()
                .code,
            "generation_mismatch"
        );
        assert!(validate_required_generation(Some(current.as_str()), &current).is_ok());
    }
}
