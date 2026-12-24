//! Error shape of `/auth/v1`: `{code, message}` plus the API version header
//! that makes `auth-js` read `code`.

use axum::{
    Json,
    http::{HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::json;
use tokio_postgres::error::SqlState;

use crate::error::ApiError;

#[derive(Debug)]
pub struct AuthError {
    status: StatusCode,
    code: &'static str,
    message: String,
    weak_password: bool,
}

macro_rules! errors {
    ($($name:ident => $status:ident, $code:literal, $message:literal;)+) => {
        impl AuthError {
            $(pub fn $name() -> Self {
                Self::new(StatusCode::$status, $code, $message)
            })+
        }
    };
}

errors! {
    invalid_credentials => BAD_REQUEST, "invalid_credentials", "Invalid login credentials";
    user_already_exists => UNPROCESSABLE_ENTITY, "user_already_exists", "User already registered";
    email_exists => UNPROCESSABLE_ENTITY, "email_exists", "A user with this email address has already been registered";
    email_not_confirmed => BAD_REQUEST, "email_not_confirmed", "Email not confirmed";
    session_not_found => FORBIDDEN, "session_not_found", "Session from session_id claim in JWT does not exist";
    session_expired => BAD_REQUEST, "session_expired", "Session has expired";
    refresh_token_not_found => BAD_REQUEST, "refresh_token_not_found", "Invalid Refresh Token: Refresh Token Not Found";
    refresh_token_already_used => BAD_REQUEST, "refresh_token_already_used", "Invalid Refresh Token: Already Used";
    signup_disabled => UNPROCESSABLE_ENTITY, "signup_disabled", "Signups not allowed for this instance";
    user_banned => BAD_REQUEST, "user_banned", "User is banned";
    otp_expired => FORBIDDEN, "otp_expired", "Email link is invalid or has expired";
    rate_limited => TOO_MANY_REQUESTS, "over_request_rate_limit", "Request rate limit reached";
    not_admin => FORBIDDEN, "not_admin", "User not allowed";
    user_not_found => NOT_FOUND, "user_not_found", "User not found";
    same_password => UNPROCESSABLE_ENTITY, "same_password", "New password should be different from the old password.";
    no_authorization => UNAUTHORIZED, "no_authorization", "This endpoint requires a valid apikey";
    bad_jwt => FORBIDDEN, "bad_jwt", "Invalid or expired JWT";
    email_provider_disabled => UNPROCESSABLE_ENTITY, "email_provider_disabled", "Email delivery is not configured";
    phone_provider_disabled => UNPROCESSABLE_ENTITY, "phone_provider_disabled", "Phone sign in is not enabled";
    provider_disabled => BAD_REQUEST, "provider_disabled", "Unsupported provider: provider is not enabled";
    reauthentication_needed => BAD_REQUEST, "reauthentication_needed", "Password update requires reauthentication";
    reauthentication_not_valid => UNPROCESSABLE_ENTITY, "reauthentication_not_valid", "Nonce has expired or is invalid";
    insufficient_aal => UNAUTHORIZED, "insufficient_aal", "AAL2 session is required for this action";
    mfa_factor_not_found => NOT_FOUND, "mfa_factor_not_found", "Factor not found";
    mfa_factor_name_conflict => UNPROCESSABLE_ENTITY, "mfa_factor_name_conflict", "A factor with this friendly name already exists";
    mfa_too_many_factors => UNPROCESSABLE_ENTITY, "too_many_enrolled_mfa_factors", "Maximum number of enrolled factors reached";
    mfa_challenge_expired => UNPROCESSABLE_ENTITY, "mfa_challenge_expired", "MFA challenge has expired or does not exist";
    mfa_verification_failed => UNPROCESSABLE_ENTITY, "mfa_verification_failed", "Invalid TOTP code entered";
    bad_oauth_state => BAD_REQUEST, "bad_oauth_state", "OAuth state is missing, expired or belongs to another browser";
    bad_oauth_callback => BAD_REQUEST, "bad_oauth_callback", "Sign in with the provider failed";
    bad_id_token => BAD_REQUEST, "bad_jwt", "ID token could not be verified";
    provider_email_needs_verification => UNPROCESSABLE_ENTITY, "provider_email_needs_verification", "The provider has not verified this email address";
    identity_already_exists => UNPROCESSABLE_ENTITY, "identity_already_exists", "Identity is already linked to a user";
    identity_not_found => NOT_FOUND, "identity_not_found", "Identity not found";
    single_identity_not_deletable => UNPROCESSABLE_ENTITY, "single_identity_not_deletable", "A user must keep at least one identity";
    phone_exists => UNPROCESSABLE_ENTITY, "phone_exists", "A user with this phone number has already been registered";
    phone_not_confirmed => BAD_REQUEST, "phone_not_confirmed", "Phone not confirmed";
    sms_send_failed => UNPROCESSABLE_ENTITY, "sms_send_failed", "Error sending the confirmation SMS";
    hook_failed => INTERNAL_SERVER_ERROR, "unexpected_failure", "Error running the access token hook";
    anonymous_disabled => UNPROCESSABLE_ENTITY, "anonymous_provider_disabled", "Anonymous sign-ins are disabled";
    bad_code_verifier => BAD_REQUEST, "bad_code_verifier", "Code challenge does not match the code verifier";
    flow_state_not_found => NOT_FOUND, "flow_state_not_found", "Invalid or expired authorization code";
    internal => INTERNAL_SERVER_ERROR, "unexpected_failure", "Internal server error";
}

impl AuthError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), weak_password: false }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "validation_failed", message)
    }

    pub fn weak_password(message: impl Into<String>) -> Self {
        let mut err = Self::new(StatusCode::UNPROCESSABLE_ENTITY, "weak_password", message);
        err.weak_password = true;
        err
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let mut body = json!({ "code": self.code, "message": self.message });
        if self.weak_password {
            body["weak_password"] = json!({ "reasons": ["length"] });
        }
        let mut res = (self.status, Json(body)).into_response();
        res.headers_mut()
            .insert(HeaderName::from_static("x-supabase-api-version"), HeaderValue::from_static("2024-01-01"));
        res
    }
}

impl From<ApiError> for AuthError {
    fn from(err: ApiError) -> Self {
        tracing::error!(%err, "identity request failed");
        Self::internal()
    }
}

impl From<deadpool_postgres::PoolError> for AuthError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        ApiError::from(err).into()
    }
}

impl From<tokio_postgres::Error> for AuthError {
    fn from(err: tokio_postgres::Error) -> Self {
        // The unique constraints that two clients can race on.
        if err.code() == Some(&SqlState::UNIQUE_VIOLATION) {
            match err.as_db_error().and_then(|e| e.constraint()) {
                Some("users_email_lower_key") => return Self::email_exists(),
                Some("users_phone_key") => return Self::phone_exists(),
                _ => {}
            }
        }
        ApiError::from(err).into()
    }
}
