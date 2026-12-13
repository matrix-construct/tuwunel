#![cfg(test)]

#[expect(dead_code)] // Only the readiness probe is used, through the boot fixture.
mod client;
mod fixture;

#[path = "fixture/push_service.rs"]
mod push_service;

#[expect(dead_code)] // Its push service needs neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

#[path = "webpush/transport.rs"]
mod transport;
