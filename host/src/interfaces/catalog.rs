//! Discover callable methods without exposing the rest of the host registry.
//! Each descriptor includes only operations granted to this caller.
use super::{Descriptor, InterfaceError, Method, Services};

/// The page cursor is the last (interface ID, major) returned. A new request
/// starts with None. Three maximum-size descriptors fit one 64 KiB reply.
pub type Position = (String, u16);
pub const PAGE_SIZE: usize = 3;
pub const LIST: Method<Option<Position>, Vec<Descriptor>> =
    Method::new("vibeshine.catalog", 1, 0, "list");

/// Iterate over the caller's visible interfaces in ID and major order.
/// Requires a grant on [`LIST`]. The first error ends iteration. Discovery
/// does not reserve an endpoint or waive validation on subsequent calls.
pub fn discover(
    services: &dyn Services,
) -> impl Iterator<Item = Result<Descriptor, InterfaceError>> + '_ {
    let mut after = None;
    let mut done = false;
    let mut page = Vec::new().into_iter();
    std::iter::from_fn(move || {
        if let Some(entry) = page.next() {
            return Some(Ok(entry));
        }
        if done {
            return None;
        }
        done = true;
        let descriptors = match LIST.call(services, &after) {
            Ok(value) => value,
            Err(error) => return Some(Err(error)),
        };
        if descriptors.len() > PAGE_SIZE {
            return Some(Err(InterfaceError::LimitExceeded));
        }
        for entry in &descriptors {
            let position = (entry.id.clone(), entry.major);
            if entry.validate().is_err() || after.as_ref().is_some_and(|last| last >= &position) {
                return Some(Err(InterfaceError::InvalidContract));
            }
            after = Some(position);
        }
        done = descriptors.len() < PAGE_SIZE;
        page = descriptors.into_iter();
        page.next().map(Ok)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interfaces::Requirement;

    struct Page(Vec<Descriptor>);
    impl Services for Page {
        fn resolve(&self, _: &Requirement) -> Result<Descriptor, InterfaceError> {
            unreachable!()
        }
        fn invoke(&self, _: &Requirement, _: &str, _: &str) -> Result<String, InterfaceError> {
            Ok(serde_json::to_string(&self.0).unwrap())
        }
    }

    fn entry(major: u16) -> Descriptor {
        Descriptor {
            id: "demo".into(),
            major,
            minor: 0,
            client_crate: None,
            operations: vec!["apply".into()],
        }
    }

    #[test]
    fn discovery_rejects_invalid_and_repeated_pages_then_stops() {
        for page in [
            vec![entry(0)],
            vec![entry(2), entry(1)],
            vec![entry(1), entry(1)],
        ] {
            let page = Page(page);
            let mut list = discover(&page);
            assert_eq!(list.next(), Some(Err(InterfaceError::InvalidContract)));
            assert_eq!(list.next(), None);
        }
        let repeated = Page(vec![entry(1), entry(2), entry(3)]);
        let mut list = discover(&repeated);
        for major in 1..=3 {
            assert_eq!(list.next(), Some(Ok(entry(major))));
        }
        assert_eq!(list.next(), Some(Err(InterfaceError::InvalidContract)));
        assert_eq!(list.next(), None);
        let excessive = Page(vec![entry(1); PAGE_SIZE + 1]);
        assert_eq!(
            discover(&excessive).next(),
            Some(Err(InterfaceError::LimitExceeded))
        );
    }
}
