//! Integration tests across the wave-1 public surface: the NEPU catalog
//! tabs/filter URL builder, the TMDB month parser, and the domain-probe
//! hostname parser. These exercise the crate exactly as the app/probe would.

use galahub_core::{domain_probe, nepu, releases};

#[test]
fn catalog_tabs_and_filter_url_build_the_real_shapes() {
    let tabs = nepu::catalog_tabs();
    assert_eq!(tabs.len(), 5);
    assert_eq!(
        tabs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["movies", "series", "cartoons", "4k", "3d"]
    );
    // 4K carries category 31; the merged URL keeps it and adds the page.
    let k4 = tabs.iter().find(|t| t.id == "4k").unwrap();
    let url = nepu::catalog_url(k4, &[], 2).unwrap();
    assert!(url.starts_with("https://nepu.us/movies?filter="));
    assert!(url.contains("31") && url.contains("newest") && url.contains("page=2"));
    // The pure filter JSON stays in the documented shape.
    assert_eq!(nepu::build_filter_json(&[]), "[]");
    assert!(nepu::build_filter_json(&[("quality".into(), "HD".into())]).contains("HD"));
}

#[test]
fn releases_month_parser_is_defensive() {
    assert_eq!(
        releases::month_bounds(2026, 12).unwrap(),
        ("2026-12-01".to_string(), "2026-12-31".to_string())
    );
    let json = r#"{"results":[{"id":1,"title":"A","release_date":"2026-12-02","poster_path":"/a.jpg"},{"id":2,"name":"B","first_air_date":"2026-12-05"}]}"#;
    let items = releases::parse_discover(json, "movie").unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].tmdb_id, 1);
    assert_eq!(items[1].release_date, "2026-12-05");
}

#[test]
fn domain_parser_only_yields_valid_hostnames() {
    let v = domain_probe::parse_domains(r#"{"domains":["nepu.us","https://vr-m.net/x","junk"]}"#);
    assert_eq!(v, vec!["nepu.us".to_string(), "vr-m.net".to_string()]);
    assert!(domain_probe::valid_hostname("nepu.us").is_some());
    assert!(domain_probe::valid_hostname("not a host").is_none());
    assert!(domain_probe::is_challenge_body("<title>Just a moment...</title>"));
}
