// Headroom outside CI's Cargo builds, which keep rustc's default as the alarm.
#![cfg_attr(not(tuwunel_strict_depth), recursion_limit = "256")]

pub mod router;

use log as _;

pub(crate) use self::router::{Ruma, State};

tuwunel_core::mod_ctor! {}
tuwunel_core::mod_dtor! {}
