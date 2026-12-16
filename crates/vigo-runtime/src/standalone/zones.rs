//! The City clock and the zones its source feeds keep. Every timetable reads
//! one clock: seconds from the query date's service-day start in the City's
//! zone. A feed declared in another zone keeps its own service days; each date
//! places them on the City clock by the difference between the two service-day
//! starts (local noon minus twelve hours), so the shift follows both zones'
//! daylight-saving rules date by date.
use super::{Result, calendar::service_epoch, fail};
use crate::ServiceInstance;
use chrono::NaiveDate;
use chrono_tz::Tz;
use serde_json::Value;
use std::collections::BTreeSet;
use vigo_gtfs::canonical_timezone;

#[derive(Debug)]
pub(crate) struct ServiceZones {
    /// The City clock's zone as the City names it: `timezone`, or for Cities
    /// written before it, the first agency zone.
    name: Option<String>,
    /// Source scopes whose service days run in a zone other than the City's.
    feeds: Vec<(String, Tz)>,
}

impl ServiceZones {
    /// The City clock of routing metadata, once its blocking features admit
    /// routing. Cities written before link resolution blocked a link and its
    /// zone (`US/Eastern`, `America/New_York`): one clock, so they route.
    pub(crate) fn admit(metadata: &Value) -> Result<Self> {
        let declared: Vec<&str> = metadata["agencyTimezones"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut zones: Vec<&str> = declared
            .iter()
            .map(|zone| canonical_timezone(zone))
            .filter(|zone| !zone.is_empty())
            .collect();
        zones.sort_unstable();
        zones.dedup();
        if metadata["blockingRoutingFeatures"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|feature| zones.len() > 1 || feature["code"] != "multiple_agency_timezones")
        {
            return fail("City contains blocking routing features");
        }
        let name = metadata["timezone"]
            .as_str()
            .filter(|zone| !zone.trim().is_empty())
            .or_else(|| declared.first().copied())
            .map(str::to_owned);
        let city = name.as_deref().map(canonical_timezone);
        let mut placed: Vec<&str> = city.into_iter().collect();
        let mut feeds = vec![];
        for store in metadata["sourceStores"].as_array().into_iter().flatten() {
            let (Some(scope), Some(declared)) =
                (store["scope"].as_str(), store["timezone"].as_str())
            else {
                continue;
            };
            let zone = canonical_timezone(declared);
            placed.push(zone);
            if Some(zone) == city {
                continue;
            }
            let Ok(parsed) = zone.parse::<Tz>() else {
                return fail(format!(
                    "Source feed {scope} declares unknown timezone {declared}; rebuild the City with a valid agency_timezone"
                ));
            };
            feeds.push((scope.to_owned(), parsed));
        }
        // Without each feed's zone, service days cannot share one clock.
        if zones.iter().any(|zone| !placed.contains(zone)) {
            return fail(
                "City feeds declare several timezones without each feed's zone; rebuild the City",
            );
        }
        Ok(Self { name, feeds })
    }

    /// The City clock's zone name; none when no agency declared one.
    pub(crate) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The City clock's zone; UTC when no agency declared one.
    pub(crate) fn clock(&self) -> Result<Tz> {
        Ok(self.name().unwrap_or("UTC").parse()?)
    }

    /// Whether some feed keeps service days in a zone other than the City's.
    pub(crate) fn shifted(&self) -> bool {
        !self.feeds.is_empty()
    }

    /// The zone of a scoped identifier's feed when it is not the City's.
    pub(crate) fn feed(&self, id: &str) -> Option<Tz> {
        if self.feeds.is_empty() {
            return None;
        }
        let (scope, _) = id.split_once('\u{1f}')?;
        self.scope(scope)
    }

    /// The zone of a source scope when it is not the City's.
    pub(crate) fn scope(&self, scope: &str) -> Option<Tz> {
        self.feeds
            .iter()
            .find(|(feed, _)| feed == scope)
            .map(|&(_, zone)| zone)
    }

    /// Service instances of every feed on the City clock of `date`: each
    /// feed's day starts at local noon minus twelve hours in its own zone,
    /// so its offset is the difference of that start and the City's on
    /// `date`, recomputed for every day. An unclocked request (`reach` None)
    /// reads `date` alone. A clocked one reads every nearby day whose services
    /// can reach its `(minimum, maximum, end)` service seconds, as the City's
    /// own previous and following days do. None when nothing is shifted.
    pub(crate) fn instances(
        &self,
        date: NaiveDate,
        reach: Option<(f64, f64, f64)>,
        mut services_on: impl FnMut(NaiveDate) -> Result<BTreeSet<String>>,
    ) -> Result<Option<Vec<ServiceInstance>>> {
        let zone = self.clock()?;
        let origin = service_epoch(zone, date)?;
        let deltas = if reach.is_some() { -3..=5 } else { 0..=0 };
        let mut instances = vec![];
        let mut starts: Vec<(Tz, i64)> = vec![];
        for delta in deltas {
            let Some(day) = date.checked_add_signed(chrono::Duration::days(delta)) else {
                continue;
            };
            starts.clear();
            let service_date = day.to_string();
            for service_id in services_on(day)? {
                let feed = self.feed(&service_id).unwrap_or(zone);
                let offset = match starts.iter().find(|(z, _)| *z == feed) {
                    Some(&(_, offset)) => offset,
                    None => {
                        let offset = service_epoch(feed, day)? - origin;
                        starts.push((feed, offset));
                        offset
                    }
                };
                if delta != 0
                    && reach.is_some_and(|(minimum, maximum, end)| {
                        (offset as f64) + minimum > end || (offset as f64) + maximum < 0.
                    })
                {
                    continue;
                }
                instances.push(ServiceInstance {
                    service_id,
                    offset_seconds: i32::try_from(offset)?,
                    service_date: service_date.clone(),
                });
            }
        }
        // The unshifted services of `date` alone read as an unclocked view.
        let date = date.to_string();
        if instances
            .iter()
            .all(|i| i.offset_seconds == 0 && i.service_date == date)
        {
            return Ok(None);
        }
        Ok(Some(instances))
    }

    /// The instant `seconds` past the City clock's origin on `date`, as the
    /// nonnegative service seconds of the feed day in `zone` that holds it:
    /// `date` itself, or the day before when the instant precedes its start.
    pub(crate) fn feed_clock(
        &self,
        zone: Tz,
        date: NaiveDate,
        seconds: f64,
    ) -> Result<(NaiveDate, f64)> {
        let instant = service_epoch(self.clock()?, date)? as f64 + seconds;
        let start = service_epoch(zone, date)? as f64;
        if instant >= start {
            return Ok((date, instant - start));
        }
        let day = date
            .pred_opt()
            .ok_or("Service date precedes supported dates")?;
        Ok((day, instant - service_epoch(zone, day)? as f64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn admit(metadata: Value) -> std::result::Result<ServiceZones, String> {
        ServiceZones::admit(&metadata).map_err(|error| error.to_string())
    }

    #[test]
    fn a_link_and_its_zone_are_one_clock_even_when_blocked_by_older_writers() {
        let zones = admit(json!({
            "agencyTimezones":["America/New_York","US/Eastern"],
            "blockingRoutingFeatures":[{"code":"multiple_agency_timezones","count":2}],
            "sourceStores":[{"scope":"metro"},{"scope":"connector"}]}))
        .unwrap();
        assert_eq!(zones.name(), Some("America/New_York"));
        assert!(!zones.shifted());
        assert_eq!(zones.clock().unwrap(), chrono_tz::America::New_York);
    }

    #[test]
    fn real_zone_differences_need_each_feeds_zone() {
        let blocked = json!({"agencyTimezones":["America/Denver","America/Phoenix"],
            "blockingRoutingFeatures":[{"code":"multiple_agency_timezones","count":2}]});
        assert!(admit(blocked).unwrap_err().contains("blocking"));
        let unrecorded = json!({"agencyTimezones":["America/Denver","America/Phoenix"]});
        assert!(admit(unrecorded).unwrap_err().contains("rebuild"));
        let other = json!({"agencyTimezones":["America/New_York"],
            "blockingRoutingFeatures":[{"code":"something_else","count":1}]});
        assert!(admit(other).unwrap_err().contains("blocking"));
        let zones = admit(json!({"timezone":"America/Denver",
            "agencyTimezones":["America/Denver","America/Phoenix"],
            "sourceStores":[{"scope":"d","timezone":"America/Denver"},
                {"scope":"p","timezone":"US/Arizona"}]}))
        .unwrap();
        assert!(zones.shifted());
        assert_eq!(
            zones.feed("p\u{1f}weekday"),
            Some(chrono_tz::America::Phoenix)
        );
        assert_eq!(zones.feed("d\u{1f}weekday"), None);
        assert_eq!(zones.feed("weekday"), None);
        let invalid = json!({"timezone":"America/Denver",
            "agencyTimezones":["America/Denver","Mars/Olympus"],
            "sourceStores":[{"scope":"d","timezone":"America/Denver"},
                {"scope":"m","timezone":"Mars/Olympus"}]});
        assert!(admit(invalid).unwrap_err().contains("Mars/Olympus"));
    }

    fn phoenix_and_denver() -> ServiceZones {
        admit(json!({"timezone":"America/Denver",
            "agencyTimezones":["America/Denver","America/Phoenix"],
            "sourceStores":[{"scope":"d","timezone":"America/Denver"},
                {"scope":"p","timezone":"America/Phoenix"}]}))
        .unwrap()
    }

    fn offsets(
        zones: &ServiceZones,
        date: &str,
        reach: Option<(f64, f64, f64)>,
    ) -> Vec<(String, String, i32)> {
        let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
        let services = |_| {
            Ok(BTreeSet::from([
                "d\u{1f}all".to_owned(),
                "p\u{1f}all".to_owned(),
            ]))
        };
        zones
            .instances(date, reach, services)
            .unwrap()
            .into_iter()
            .flatten()
            .map(|i| {
                (
                    i.service_date,
                    i.service_id.replace('\u{1f}', ":"),
                    i.offset_seconds,
                )
            })
            .collect()
    }

    #[test]
    fn each_date_places_a_feed_by_its_own_daylight_saving_rules() {
        let zones = phoenix_and_denver();
        let day = |date: &str, offset: i32| {
            vec![
                (date.to_owned(), "d:all".to_owned(), 0),
                (date.to_owned(), "p:all".to_owned(), offset),
            ]
        };
        // Both zones keep UTC-7 until Denver springs forward on March 8.
        assert_eq!(offsets(&zones, "2026-03-07", None), Vec::new());
        assert_eq!(offsets(&zones, "2026-03-08", None), day("2026-03-08", 3600));
        assert_eq!(offsets(&zones, "2026-07-01", None), day("2026-07-01", 3600));
        assert_eq!(offsets(&zones, "2026-10-31", None), day("2026-10-31", 3600));
        assert_eq!(offsets(&zones, "2026-11-01", None), Vec::new());
        // A clocked view keeps the overnight tail of Phoenix's previous day,
        // which ends an hour later on Denver's clock in summer.
        let summer = offsets(&zones, "2026-07-02", Some((0., 90_000., 3_600.)));
        assert!(summer.contains(&("2026-07-01".into(), "p:all".into(), 3600 - 86_400)));
        assert!(summer.contains(&("2026-07-01".into(), "d:all".into(), -86_400)));
        assert!(summer.contains(&("2026-07-02".into(), "p:all".into(), 3600)));
        // Denver's service day before the fall-back is 25 hours long, while
        // Phoenix's is 24: the previous days start an hour apart again.
        let fall = offsets(&zones, "2026-11-01", Some((0., 90_000., 3_600.)));
        assert!(fall.contains(&("2026-10-31".into(), "d:all".into(), -90_000)));
        assert!(fall.contains(&("2026-10-31".into(), "p:all".into(), -86_400)));
        assert!(fall.contains(&("2026-11-01".into(), "p:all".into(), 0)));
    }

    #[test]
    fn feed_clocks_hold_the_same_instant() {
        let zones = admit(json!({"timezone":"America/Denver",
            "agencyTimezones":["America/Denver","America/Phoenix"],
            "sourceStores":[{"scope":"p","timezone":"America/Phoenix"}]}))
        .unwrap();
        let phoenix = chrono_tz::America::Phoenix;
        let summer = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
        let winter = NaiveDate::from_ymd_opt(2026, 1, 7).unwrap();
        // Phoenix keeps standard time: an hour behind Denver in summer only.
        assert_eq!(
            zones.feed_clock(phoenix, summer, 9. * 3600.).unwrap(),
            (summer, 8. * 3600.)
        );
        assert_eq!(
            zones.feed_clock(phoenix, winter, 9. * 3600.).unwrap(),
            (winter, 9. * 3600.)
        );
        // Before Phoenix's day starts, the instant belongs to its previous day.
        assert_eq!(
            zones.feed_clock(phoenix, summer, 1800.).unwrap(),
            (summer.pred_opt().unwrap(), 23.5 * 3600.)
        );
    }
}
