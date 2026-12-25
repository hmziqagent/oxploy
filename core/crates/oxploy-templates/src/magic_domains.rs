//! The values of `SERVICE_URL_*` and `SERVICE_FQDN_*` as the domains of the
//! compose have them now.

use std::collections::{BTreeMap, BTreeSet};

use crate::magic::{MagicScan, MagicVariable};

/// An enabled domain of a compose.
#[derive(Debug, Clone, Copy)]
pub struct DomainRow<'a> {
    /// The compose service it routes to.
    pub service_name: &'a str,
    /// Its host.
    pub host: &'a str,
    /// Whether it is served over HTTPS.
    pub https: bool,
    /// The container port it routes to.
    pub port: Option<u16>,
    /// The path it routes.
    pub path: Option<&'a str>,
    /// Whether it is the primary domain.
    pub is_primary: bool,
    /// Its place among the domains of the compose.
    pub key: i32,
}

/// The value of every host and URL variable of `scan` that a domain answers
/// for. A variable with a port follows the domain of that port; one without
/// follows a domain of a port its name declares, else any domain of its
/// service when the service has no other name. Of several, the primary one
/// wins, then a host of the user's own over a generated `sslip.io` one, then
/// the oldest. A variable with no such domain is not in the answer.
#[must_use]
pub fn follow(scan: &MagicScan, rows: &[DomainRow<'_>]) -> BTreeMap<String, String> {
    let domain_variables: Vec<(&str, &MagicVariable)> = scan
        .variables
        .iter()
        .filter(|variable| variable.is_domain())
        .filter_map(|variable| variable.name.as_deref().map(|name| (name, variable)))
        .collect();
    let owner = |name: &str| {
        domain_variables
            .iter()
            .filter(|(other, _)| *other == name)
            .find(|(_, variable)| variable.declared)
            .or_else(|| domain_variables.iter().find(|(other, _)| *other == name))
            .map(|(_, variable)| variable.service.as_str())
    };
    let names: BTreeSet<&str> = domain_variables.iter().map(|(name, _)| *name).collect();
    let mut values = BTreeMap::new();
    for &name in &names {
        let Some(service) = owner(name) else {
            continue;
        };
        let ports: BTreeSet<u16> = domain_variables
            .iter()
            .filter(|(other, _)| *other == name)
            .filter_map(|(_, variable)| variable.port)
            .collect();
        let alone = names.iter().filter(|other| owner(other) == Some(service)).count() == 1;
        let of_service = || rows.iter().filter(|row| row.service_name == service);
        let mut base = best(of_service().filter(|row| {
            row.port.is_some_and(|port| ports.contains(&port) || scan.default_port == Some(port))
        }));
        if base.is_none() && alone {
            base = best(of_service());
        }
        let asked =
            std::iter::once((None, base)).chain(ports.iter().map(|&port| {
                (Some(port), best(of_service().filter(|row| row.port == Some(port))))
            }));
        for (port, row) in asked {
            let Some(row) = row else {
                continue;
            };
            let suffix = port.map_or(String::new(), |port| format!("_{port}"));
            let with_port = port.map_or(String::new(), |port| format!(":{port}"));
            let path = row.path.filter(|path| *path != "/").unwrap_or_default();
            let scheme = if row.https { "https" } else { "http" };
            let fqdn = format!("{}{path}{with_port}", row.host);
            values.insert(format!("SERVICE_URL_{name}{suffix}"), format!("{scheme}://{fqdn}"));
            values.insert(format!("SERVICE_FQDN_{name}{suffix}"), fqdn);
        }
    }
    values
}

fn best<'a, 'b>(rows: impl Iterator<Item = &'b DomainRow<'a>>) -> Option<&'b DomainRow<'a>>
where
    'a: 'b,
{
    rows.min_by_key(|row| (!row.is_primary, row.host.ends_with(".sslip.io"), row.key))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::magic::scan_compose;

    fn row<'a>(service: &'a str, host: &'a str, port: u16, key: i32) -> DomainRow<'a> {
        DomainRow {
            service_name: service,
            host,
            https: false,
            port: Some(port),
            path: None,
            is_primary: false,
            key,
        }
    }

    #[test]
    fn urls_follow_the_domain_of_their_port() {
        let scan = scan_compose(
            "services:\n  web:\n    image: a\n    environment:\n      - SERVICE_URL_API_3000\n      - SERVICE_URL_ADMIN_4000\n",
        )
        .unwrap();
        let api = row("web", "api-app-1-2.sslip.io", 3000, 1);
        let custom =
            DomainRow { https: true, path: Some("/v1"), ..row("web", "api.example.com", 3000, 3) };
        let admin = row("web", "admin.example.com", 4000, 2);
        let values = follow(&scan, &[api, admin, custom]);

        assert_eq!(values["SERVICE_URL_API"], "https://api.example.com/v1");
        assert_eq!(values["SERVICE_URL_API_3000"], "https://api.example.com/v1:3000");
        assert_eq!(values["SERVICE_FQDN_ADMIN"], "admin.example.com");
        assert_eq!(values["SERVICE_FQDN_ADMIN_4000"], "admin.example.com:4000");
        assert!(follow(&scan, &[]).is_empty());
    }

    #[test]
    fn a_name_alone_on_its_service_follows_an_edited_port() {
        let scan = scan_compose(
            "services:\n  web:\n    image: a\n    environment:\n      - SERVICE_URL_APP\n",
        )
        .unwrap();
        let primary = DomainRow { is_primary: true, ..row("web", "chosen.example.com", 8080, 5) };
        let values = follow(&scan, &[row("web", "first.example.com", 80, 1), primary]);
        assert_eq!(values["SERVICE_URL_APP"], "http://chosen.example.com");
    }
}
