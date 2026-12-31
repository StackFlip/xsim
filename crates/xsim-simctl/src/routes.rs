//! The named routes of `simctl location`. The names are Apple's, the points are our own: they lie near real
//! roads in California and don't follow every bend.

use crate::parse_dev::LocationAction;

/// A route ends some time. This many laps are hours of running.
const LAPS: usize = 40;

struct Route {
    name: &'static str,
    /// In metres per second.
    speed: f64,
    laps: usize,
    points: &'static [(f64, f64)],
}

/// Around the blocks east of Apple Park.
const BLOCKS: &[(f64, f64)] = &[
    (37.3374, -122.0149),
    (37.3374, -122.0060),
    (37.3318, -122.0060),
    (37.3300, -122.0060),
    (37.3300, -122.0145),
    (37.3340, -122.0149),
];

/// A longer way through Cupertino and Sunnyvale.
const TOWN: &[(f64, f64)] = &[
    (37.3230, -122.0322),
    (37.3374, -122.0322),
    (37.3520, -122.0322),
    (37.3520, -122.0149),
    (37.3374, -122.0149),
    (37.3230, -122.0143),
];

/// North along Interstate 280.
const FREEWAY: &[(f64, f64)] = &[
    (37.3335, -122.0322),
    (37.3330, -122.0560),
    (37.3400, -122.0690),
    (37.3620, -122.1120),
    (37.3840, -122.1600),
    (37.4040, -122.1950),
    (37.4190, -122.2170),
    (37.4400, -122.2540),
    (37.4640, -122.2870),
    (37.4950, -122.3200),
    (37.5230, -122.3580),
    (37.5660, -122.4000),
    (37.6120, -122.4300),
    (37.6370, -122.4560),
    (37.6760, -122.4710),
];

const ROUTES: &[Route] = &[
    Route {
        name: "City Run",
        speed: 3.3,
        laps: LAPS,
        points: BLOCKS,
    },
    Route {
        name: "City Bicycle Ride",
        speed: 6.5,
        laps: LAPS,
        points: TOWN,
    },
    Route {
        name: "Freeway Drive",
        speed: 30.0,
        laps: 1,
        points: FREEWAY,
    },
    Route {
        name: "Apple",
        speed: 0.0,
        laps: 1,
        points: &[(37.334_606, -122.009_102)],
    },
];

/// The table that `location list` prints.
pub(crate) fn table() -> String {
    let mut out = format!("{:<21}Description\n{}\n", "Name", "=".repeat(56));
    for Route { name, .. } in ROUTES {
        crate::execute::push_fmt(&mut out, format_args!("{name:<21}{name}\n"));
    }
    out.push('\n');
    out
}

/// What `location run` has to do for the route `name`.
pub(crate) fn find(name: &str) -> Option<LocationAction> {
    let route = ROUTES.iter().find(|route| route.name == name)?;
    let text = |(lat, lon): &(f64, f64)| (lat.to_string(), lon.to_string());
    if let [only] = route.points {
        let (lat, lon) = text(only);
        return Some(LocationAction::Set { lat, lon });
    }
    let laps = (0..route.laps).flat_map(|_| route.points);
    // The last lap ends where the first one began.
    let end = route.points.first().filter(|_| route.laps > 1);
    Some(LocationAction::Start {
        waypoints: laps.chain(end).map(text).collect(),
        interval_secs: None,
        speed_mps: Some(route.speed.to_string()),
        distance_m: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_has_apples_names_in_apples_columns() {
        let table = table();
        assert!(
            table.starts_with("Name                 Description\n=====") && table.ends_with("\n\n")
        );
        assert!(table.contains("\nCity Bicycle Ride    City Bicycle Ride\n"));
        assert_eq!(table.lines().nth(1).map(str::len), Some(56));
    }

    #[test]
    fn a_wrong_place_is_refused_with_apples_words() {
        let args = ["location", "A", "set", "frobnicate"].map(str::to_owned);
        let refused = crate::parse_simctl_args(&args).unwrap_err().outcome();
        assert_eq!(refused.exit_code, 1);
        assert_eq!(
            refused.stderr,
            "Invalid latitude,longitude pair: frobnicate\n"
        );
    }

    #[test]
    fn a_run_goes_round_and_a_drive_goes_one_way() {
        let Some(LocationAction::Start { waypoints, .. }) = find("City Run") else {
            panic!("City Run is not a route");
        };
        assert_eq!(waypoints.len(), LAPS * BLOCKS.len() + 1);
        assert_eq!(waypoints.first(), waypoints.last());
        let Some(LocationAction::Start { waypoints, .. }) = find("Freeway Drive") else {
            panic!("Freeway Drive is not a route");
        };
        assert_eq!(waypoints.len(), FREEWAY.len());
        assert!(matches!(find("Apple"), Some(LocationAction::Set { .. })));
        assert_eq!(find("city run"), None);
    }
}
