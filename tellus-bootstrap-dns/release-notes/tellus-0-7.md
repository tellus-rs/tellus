### This release requires tellus 0.7

`DnsSeeds` implements `tellus::cluster::SeedDiscovery`, so the tellus it is built against is part of
this crate's API. This release depends on tellus 0.7, and its `DnsSeeds` cannot be passed to the
`cluster::bootstrap` of tellus 0.6. Upgrade tellus to 0.7 together with this crate.
