use crate::RuntimeError;
use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use pp_api::{ApiError, BackupError, CapacityDetails, ErrorCode, ErrorEnvelope};
use pp_vmm::VmmError;
use std::{borrow::Cow, fmt::Display};

const RETRY_AFTER_SECONDS: &str = "2";

pub(crate) fn set_retry_after(response: &mut Response) {
    response.headers_mut().insert(
        header::RETRY_AFTER,
        header::HeaderValue::from_static(RETRY_AFTER_SECONDS),
    );
}

pub(crate) struct HttpError {
    status: StatusCode,
    code: ErrorCode,
    message: Cow<'static, str>,
    details: Option<CapacityDetails>,
}

impl HttpError {
    pub(crate) fn new(
        status: StatusCode,
        code: ErrorCode,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn bad_request(message: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, message)
    }

    pub(crate) fn not_found(message: &'static str) -> Self {
        Self::new(StatusCode::NOT_FOUND, ErrorCode::NotFound, message)
    }

    pub(crate) fn code(&self) -> &ErrorCode {
        &self.code
    }

    pub(crate) fn create_queue_full() -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::CreateQueueFull,
            "sandbox create queue is full",
        )
    }

    pub(crate) fn create_queue_timeout() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::CreateQueueTimeout,
            "sandbox create worker wait expired",
        )
    }

    pub(crate) fn lifecycle_busy() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::LifecycleBusy,
            "sandbox lifecycle workers are busy",
        )
    }

    pub(crate) fn internal(error: impl Display) -> Self {
        tracing::error!(%error, "runtime request failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            "internal error",
        )
    }

    pub(crate) fn api_error(self) -> ApiError {
        ApiError {
            code: self.code,
            message: self.message.into(),
            details: self.details,
        }
    }
}

impl From<RuntimeError> for HttpError {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::NotFound(message) => Self::not_found(message),
            RuntimeError::StorageUnavailable => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::StorageUnavailable,
                "runtime state storage is unavailable",
            ),
            RuntimeError::SandboxDead => Self::new(
                StatusCode::GONE,
                ErrorCode::SandboxDead,
                "sandbox VM exited",
            ),
            RuntimeError::BadRequest(message) => Self::bad_request(message),
            RuntimeError::Forbidden(message) => {
                Self::new(StatusCode::FORBIDDEN, ErrorCode::Forbidden, message)
            }
            RuntimeError::Store(pp_store::StoreError::InvalidVcpu(_)) => {
                Self::bad_request(pp_profile::INVALID_VCPU_MESSAGE)
            }
            RuntimeError::Conflict(message) => {
                Self::new(StatusCode::CONFLICT, ErrorCode::Conflict, message)
            }
            RuntimeError::Store(pp_store::StoreError::TeardownFence(_)) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::TeardownDraining,
                "admission is fenced for teardown",
            ),
            RuntimeError::Store(pp_store::StoreError::HostedDraining) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "hosted admissions are draining",
            ),
            RuntimeError::Capacity(details) => Self {
                status: StatusCode::CONFLICT,
                code: ErrorCode::CapacityExceeded,
                message: "sandbox capacity reached".into(),
                details: Some(details),
            },
            error @ RuntimeError::ImageNotInstalled { .. } => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                ErrorCode::ImageNotInstalled,
                error.to_string(),
            ),
            RuntimeError::WakeCapacity => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::LifecycleBusy,
                "not enough room to wake the sandbox",
            ),
            RuntimeError::ImageUnchecked => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::LifecycleBusy,
                "the server is still checking its sandbox image after a start; try again shortly",
            ),
            RuntimeError::NodeOutdated => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::LifecycleBusy,
                "the sandbox node runs an older release; finish the upgrade and retry",
            ),
            RuntimeError::Driver(VmmError::SleepUnavailable) => Self::new(
                StatusCode::NOT_IMPLEMENTED,
                ErrorCode::NotImplemented,
                "sleep is unavailable for this sandbox",
            ),
            RuntimeError::Driver(error @ VmmError::SleepTooSlow { .. }) => Self::new(
                StatusCode::NOT_IMPLEMENTED,
                ErrorCode::NotImplemented,
                error.to_string(),
            ),
            RuntimeError::Driver(VmmError::SleepBusy) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "sandbox is active or changing power state",
            ),
            RuntimeError::Driver(VmmError::SleepStorageBusy) => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::LifecycleBusy,
                "checkpoint storage did not respond in time; retry sleep",
            ),
            RuntimeError::Driver(VmmError::CaptureUnconfirmed) => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::BackupBusy,
                "the node did not confirm that disk capture finished",
            ),
            RuntimeError::Driver(VmmError::WakeMemoryLossRequired) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "the saved memory cannot be used; to start from disk, wake with \"allow_memory_loss\": true",
            ),
            RuntimeError::Driver(VmmError::ColdWakeExhausted) => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::GuestQueueTimeout,
                "sandbox could not start from disk after three attempts",
            ),
            RuntimeError::Driver(VmmError::SleepCheckpointIncompatible) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "sleep checkpoint format or guest protocol is incompatible with this runtime",
            ),
            RuntimeError::Driver(VmmError::BootConfirmationRequired) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "waiting for placement confirmation after reboot",
            ),
            RuntimeError::Driver(VmmError::GuestUnavailable) => Self::new(
                StatusCode::NOT_IMPLEMENTED,
                ErrorCode::NotImplemented,
                "guest operations are unavailable",
            ),
            RuntimeError::Driver(VmmError::GuestBusy) => Self::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "sandbox guest operation limit reached",
            ),
            RuntimeError::Driver(VmmError::GuestQueueFull) => Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                ErrorCode::GuestQueueFull,
                "guest operation queue is full",
            ),
            RuntimeError::Driver(VmmError::GuestQueueTimeout) => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::GuestQueueTimeout,
                "guest operation worker wait expired",
            ),
            RuntimeError::Backup(error) => match error {
                BackupError::Disabled => Self::new(
                    StatusCode::NOT_IMPLEMENTED,
                    ErrorCode::NotImplemented,
                    "state backup is disabled",
                ),
                BackupError::Busy => Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    ErrorCode::BackupBusy,
                    "state backup worker is busy",
                ),
                BackupError::Missing => Self::not_found("snapshot not found"),
                BackupError::Incompatible | BackupError::Corrupt | BackupError::Limit => Self::new(
                    StatusCode::CONFLICT,
                    ErrorCode::SnapshotInvalid,
                    "snapshot or sandbox disk is incompatible, corrupt, or outside the supported limits",
                ),
                BackupError::Unavailable | BackupError::Capture => Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    ErrorCode::BackupUnavailable,
                    "state backup operation failed",
                ),
            },
            RuntimeError::ReservationCommit(error)
                if matches!(*error, pp_store::StoreError::TeardownFence(_)) =>
            {
                Self::new(
                    StatusCode::CONFLICT,
                    ErrorCode::TeardownDraining,
                    "admission is fenced for teardown",
                )
            }
            error => Self::internal(error),
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let status = self.status;
        let retry = matches!(
            self.code,
            ErrorCode::LifecycleBusy
                | ErrorCode::CreateQueueFull
                | ErrorCode::CreateQueueTimeout
                | ErrorCode::GuestQueueFull
                | ErrorCode::GuestQueueTimeout
                | ErrorCode::BackupBusy
        );
        let body = ErrorEnvelope {
            error: self.api_error(),
        };
        let mut response = (status, Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        }
        if retry {
            set_retry_after(&mut response);
        }
        response
    }
}
