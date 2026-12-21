use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;

pub const TIMEZONE: &str = "Asia/Ho_Chi_Minh";
pub const PORTAL_BASE_URL: &str = "https://student.eduone.edu.vn";
pub const API_BASE_URL: &str = "https://eduone.edu.vn";
pub const API_VERSION_PATH: &str = "/api/v1";
pub const CLIENT_DOMAIN: &str = "student.eduone.edu.vn";
pub const PROFILE_TYPE: &str = "student";

pub const LOGIN_API_PATH: &str = "/api/v1/auth/login";
pub const CHECK_AUTH_API_PATH: &str = "/api/v1/auth/check-is-authenticated";
pub const GENERATE_STUDENT_TOKEN_API_PATH: &str = "/api/v1/auth/generate-student-token";
pub const PROFILE_INFOS_API_PATH: &str = "/api/v1/students/student-profile-infos";
pub const USERS_ME_API_PATH: &str = "/api/v1/users/me";
pub const CALENDAR_EVENTS_PATH: &str = "/api/v1/student-academics/timetables/calendar-events";
pub const STUDY_MERGE_GAP_MINUTES: i64 = 15;

#[derive(Error, Debug)]
pub enum CryptoError {
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("session is invalid: {0}")]
    InvalidSession(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct EduOneSession {
    #[serde(alias = "accessToken")]
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "refreshToken")]
    pub refresh_token: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "profileId",
        alias = "userId",
        alias = "user_id"
    )]
    pub profile_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "studentProfileInfoIds"
    )]
    pub student_profile_info_ids: Vec<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl EduOneSession {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into(),
            ..Default::default()
        }
    }

    pub fn validate(&self) -> Result<(), CryptoError> {
        if self.access_token.trim().is_empty() {
            return Err(CryptoError::InvalidSession("missing access_token".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_eduone_session_deserializes_snake_and_camel_case() {
        let snake = r#"{"access_token":"acc-1","refresh_token":"ref-1","profile_id":"prof-1"}"#;
        let parsed: EduOneSession = serde_json::from_str(snake).unwrap();
        assert_eq!(parsed.access_token, "acc-1");
        assert_eq!(parsed.refresh_token.as_deref(), Some("ref-1"));
        assert_eq!(parsed.profile_id.as_deref(), Some("prof-1"));

        let camel = r#"{"accessToken":"acc-2","refreshToken":"ref-2","profileId":"prof-2"}"#;
        let parsed_camel: EduOneSession = serde_json::from_str(camel).unwrap();
        assert_eq!(parsed_camel.access_token, "acc-2");
        assert_eq!(parsed_camel.refresh_token.as_deref(), Some("ref-2"));
        assert_eq!(parsed_camel.profile_id.as_deref(), Some("prof-2"));
    }
}
