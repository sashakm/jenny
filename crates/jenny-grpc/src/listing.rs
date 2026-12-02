//! Listings over gRPC: REST's filter syntax in string fields (ADR-010, ADR-021).

use jenny_core::domain::{Criteria, DomainError};

/// The [`Criteria`] a listing request message asks for, parsed by the same code as
/// REST's `?page=…&sort=…&filter=…` ([`Criteria::from_params`]), so the two protocols
/// accept exactly the same listings.
///
/// The convention for a request message:
///
/// ```text
/// message ListNotes {
///   uint32 page = 1;               // 1-based; 0 (unset) is the first page
///   uint32 page_size = 2;          // 0 (unset) is the default size
///   repeated string sort = 3;      // `title`, `-created_at`, `title:desc`
///   repeated string filter = 4;    // `status:eq:active`, `title:contains:milk`
/// }
/// ```
///
/// proto3 cannot tell an unset number from zero, so `0` means "not given" for `page` and
/// `page_size`; any other value is checked as REST checks it (`page_size` at most
/// [`MAX_PAGE_SIZE`](jenny_core::domain::MAX_PAGE_SIZE)). A malformed sort or filter is
/// [`DomainError::Invalid`], `INVALID_ARGUMENT` on the wire. The response is the same
/// wrapper DTO the REST list returns (`NoteList { items }`).
///
/// ```
/// let criteria = jenny_grpc::listing(2, 20, &["-title".into()], &["archived:eq:false".into()])?;
/// assert_eq!(criteria.page.offset(), 20);
/// assert!(jenny_grpc::listing(0, 0, &[], &["nope".into()]).is_err());
/// # Ok::<(), jenny_core::domain::DomainError>(())
/// ```
pub fn listing(
    page: u32,
    page_size: u32,
    sort: &[String],
    filter: &[String],
) -> Result<Criteria, DomainError> {
    let numbers = [("page", page), ("page_size", page_size)]
        .into_iter()
        .filter(|(_, value)| *value != 0)
        .map(|(key, value)| (key, value.to_string()));
    let lists = sort
        .iter()
        .map(|value| ("sort", value.clone()))
        .chain(filter.iter().map(|value| ("filter", value.clone())));
    Criteria::from_params(numbers.chain(lists))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jenny_core::domain::query::{Check, Ordering};

    #[test]
    fn the_fields_read_as_the_rest_parameters_do() {
        let criteria = listing(
            3,
            10,
            &["-title".into(), "created_at".into()],
            &["status:active".into(), "title:contains:milk".into()],
        )
        .unwrap();
        assert_eq!(criteria.page.number(), Some(3));
        assert_eq!(criteria.page.size(), Some(10));
        assert_eq!(criteria.sort[0].ordering(), Ordering::Desc);
        assert_eq!(criteria.filter[1].check(), Check::Contains);
    }

    #[test]
    fn zeros_are_unset_and_bad_values_invalid() {
        assert!(listing(0, 0, &[], &[]).unwrap().page.is_unset());
        assert!(matches!(
            listing(0, 5000, &[], &[]),
            Err(DomainError::Invalid { .. })
        ));
        assert!(listing(0, 0, &["title;drop".into()], &[]).is_err());
    }
}
