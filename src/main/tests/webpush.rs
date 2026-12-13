#![cfg(test)]

#[expect(dead_code)] // Room creation and field reads go unused here.
mod client;
mod fixture;

#[path = "client/get.rs"]
mod get;

#[path = "webpush/harness.rs"]
mod harness;

#[path = "fixture/push_service.rs"]
mod push_service;

#[expect(dead_code)] // Its push service needs neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

#[path = "webpush/ack.rs"]
mod ack;

#[path = "webpush/register.rs"]
mod register;

#[path = "webpush/transport.rs"]
mod transport;
