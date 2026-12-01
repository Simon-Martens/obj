use super::*;
#[test]
fn normalized_prefixes_and_families() {
    for s in [
        "1.2.3.4/0",
        "1.2.3.4/1",
        "1.2.3.4/31",
        "1.2.3.4/32",
        "2001:db8::1/0",
        "::1/64",
        "::1/127",
        "::1/128",
    ] {
        let c = CidrRange::parse(s).unwrap();
        let (lo, hi) = c.bounds();
        assert_eq!(lo, c.net);
        assert!(c.contains(hi));
        assert!(c.contains(IpKey::parse(s.split('/').next().unwrap()).unwrap()));
    }
    assert_eq!(
        CidrRange::parse("192.168.1.42/24").unwrap().net.format(),
        "192.168.1.0"
    );
    assert_ne!(IpKey::parse("127.0.0.1"), IpKey::parse("::ffff:127.0.0.1"));
}
