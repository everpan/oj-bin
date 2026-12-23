use super::*;

#[test]
fn sql_trace_config_resolve_dev_and_explicit() {
    let cfg = crate::config::SqlTraceCfg {
        enabled: None,
        redact_params: false,
        slow_ms: 12.5,
        to_log: false,
    };
    let r1 = SqlTraceConfig::resolve(&cfg, true);
    assert!(r1.enabled && !r1.redact_params && !r1.to_log && r1.slow_ms == 12.5);
    let r2 = SqlTraceConfig::resolve(&cfg, false);
    assert!(!r2.enabled);
    let cfg2 = crate::config::SqlTraceCfg {
        enabled: Some(true),
        ..cfg
    };
    assert!(SqlTraceConfig::resolve(&cfg2, false).enabled);
}
