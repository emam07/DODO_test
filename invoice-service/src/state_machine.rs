use crate::{errors::AppError, models::InvoiceState};

/// Returns Ok(()) if the transition is valid, Err with a human message otherwise.
/// This is checked in addition to the DB-level conditional UPDATE — it gives
/// callers a clear error message before hitting the DB.
pub fn validate_pay_transition(current: &InvoiceState) -> Result<(), AppError> {
    match current {
        InvoiceState::Open => Ok(()),
        InvoiceState::Paying => Err(AppError::Conflict(
            "A payment is already in progress for this invoice.".into(),
        )),
        InvoiceState::Paid => Err(AppError::Conflict(
            "Invoice is already paid.".into(),
        )),
        InvoiceState::Void => Err(AppError::Conflict(
            "Invoice has been voided and cannot be paid.".into(),
        )),
        InvoiceState::Uncollectible => Err(AppError::Conflict(
            "Invoice is marked uncollectible and cannot be paid.".into(),
        )),
    }
}

pub fn validate_void_transition(current: &InvoiceState) -> Result<(), AppError> {
    match current {
        InvoiceState::Open => Ok(()),
        InvoiceState::Paying => Err(AppError::Conflict(
            "Cannot void an invoice while a payment is in progress.".into(),
        )),
        InvoiceState::Paid => Err(AppError::Conflict(
            "Cannot void an invoice that is already paid.".into(),
        )),
        InvoiceState::Void => Err(AppError::Conflict(
            "Invoice is already void.".into(),
        )),
        InvoiceState::Uncollectible => Err(AppError::Conflict(
            "Cannot void an uncollectible invoice.".into(),
        )),
    }
}

pub fn validate_uncollectible_transition(current: &InvoiceState) -> Result<(), AppError> {
    match current {
        InvoiceState::Open => Ok(()),
        _ => Err(AppError::Conflict(format!(
            "Only open invoices can be marked uncollectible (current state: {:?}).",
            current
        ))),
    }
}
