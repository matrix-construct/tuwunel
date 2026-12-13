#![cfg(test)]

mod client;
mod fixture;

#[path = "client/get.rs"]
mod get;

#[path = "webpush/harness.rs"]
mod harness;

#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/obligations.rs"]
mod obligations;

#[path = "fixture/push_service.rs"]
mod push_service;

#[path = "client/put.rs"]
mod put;

#[path = "fixture/queue.rs"]
mod queue;

#[expect(dead_code)] // Its push service needs neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

#[path = "webpush/ack.rs"]
mod ack;

#[path = "webpush/deliver.rs"]
mod deliver;

#[path = "webpush/register.rs"]
mod register;

#[path = "webpush/transport.rs"]
mod transport;
