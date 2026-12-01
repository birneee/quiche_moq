use moq_core::LocationFilter;
use moq_core::wire::Location;

/// Locations passing a SUBSCRIPTION_FILTER (draft-ietf-moq-transport-16 §9.2.2.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilterRange {
    /// Start Location, inclusive. `None` without content (the draft defines it as `{0, 0}` then, equivalent to no
    /// start).
    pub start: Option<Location>,
    /// `AbsoluteRange`'s End Group, inclusive.
    pub end_group: Option<u64>,
}

impl FilterRange {
    /// Resolves `filter` relative to `largest`, the Largest Object reported to the subscriber (§5.1.2).
    pub fn resolve(filter: LocationFilter, largest: Option<Location>) -> Self {
        let start = match filter {
            LocationFilter::NextGroupStart => largest.map(|l| Location { group: l.group + 1, object: 0 }),
            LocationFilter::LargestObject => largest.map(Location::next),
            LocationFilter::AbsoluteStart { start } | LocationFilter::AbsoluteRange { start, .. } => Some(start),
        };
        Self { start, end_group: filter.end_group() }
    }

    pub fn contains(&self, loc: Location) -> bool {
        self.start.is_none_or(|start| loc >= start) && self.end_group.is_none_or(|end| loc.group <= end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    #[test]
    fn a_filter_resolves_against_the_largest_object() {
        let largest = Some(loc(3, 5));
        assert_eq!(FilterRange::resolve(LocationFilter::NextGroupStart, largest).start, Some(loc(4, 0)));
        assert_eq!(FilterRange::resolve(LocationFilter::LargestObject, largest).start, Some(loc(3, 6)));
        // without content everything passes
        assert_eq!(FilterRange::resolve(LocationFilter::NextGroupStart, None), FilterRange::default());
        let range = FilterRange::resolve(LocationFilter::AbsoluteRange { start: loc(1, 2), end_group: 2 }, largest);
        assert!(!range.contains(loc(1, 1)) && range.contains(loc(1, 2)) && range.contains(loc(2, 9)) && !range.contains(loc(3, 0)));
    }
}
