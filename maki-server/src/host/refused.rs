//! What the host answers a client it cannot serve.

use maki_protocol::{ApiError, RejectCode, SessionId, SubscriptionId};
use maki_storage::sessions::SessionError;

pub(super) fn storage_error(session: &SessionId, error: &SessionError) -> ApiError {
    if error.is_not_found() {
        not_found(session)
    } else if error.is_busy() {
        ApiError::AlreadyOpen {
            session: session.clone(),
        }
    } else {
        internal(error)
    }
}

pub(super) fn internal(error: &impl ToString) -> ApiError {
    ApiError::Internal {
        message: error.to_string(),
    }
}

pub(super) fn not_found(session: &SessionId) -> ApiError {
    ApiError::NotFound {
        session: session.clone(),
    }
}

pub(super) fn ended(session: &SessionId) -> ApiError {
    ApiError::Ended {
        session: session.clone(),
    }
}

pub(super) fn not_subscribed(subscription: &SubscriptionId) -> ApiError {
    ApiError::NotSubscribed {
        subscription: subscription.clone(),
    }
}

pub(super) fn rejected(code: RejectCode, message: &str) -> ApiError {
    ApiError::Rejected {
        code,
        message: message.into(),
    }
}

pub(super) fn unsupported(feature: &str) -> ApiError {
    ApiError::Unsupported {
        feature: feature.into(),
    }
}
