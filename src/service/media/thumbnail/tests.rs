#![cfg(test)]

mod finish;
mod store;

use std::{
	cell::Cell,
	env::temp_dir,
	fs::remove_dir_all,
	iter::repeat_with,
	path::{Path, PathBuf},
	process::id as process_id,
	sync::{
		Arc, Condvar, Mutex,
		atomic::{AtomicUsize, Ordering::SeqCst},
	},
	time::Duration,
};

use futures::{pin_mut, poll};
use image::{
	ExtendedColorType, Frame, ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage,
	codecs::{gif::GifEncoder, jpeg::JpegEncoder, webp::WebPEncoder},
};
use tokio::{
	runtime::{Builder, Handle},
	select,
	sync::{Notify, Semaphore, oneshot::channel as oneshot_channel},
	task::JoinHandle,
	task_local,
	time::timeout,
};
use tracing::subscriber::NoSubscriber;
use tuwunel_core::{
	Result, Server,
	config::{Config, Figment, Sources},
	implement,
	log::{LogLevelReloadHandles, Logging, capture::State},
	metrics::Metrics,
	ruma::Mxc,
};

use super::{
	super::data::Metadata,
	Animate, Dim,
	encode::encode_frames,
	generate::{picture_dim, reader},
};
use crate::Services;

const SOURCE: &[u8] = b"not a picture";

#[derive(Clone, Copy, Eq, PartialEq)]
enum Pause {
	BeforeSubmit,
	Worker,
	Caller,
}

#[derive(Default)]
struct Event {
	count: AtomicUsize,
	notify: Notify,
}

#[derive(Default)]
pub(super) struct BlockingGate {
	state: Mutex<Gate>,
	notify: Condvar,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Gate {
	#[default]
	Closed,
	Open,
}

struct AsyncGate(Semaphore);

pub(super) struct AnimationControl {
	pause: Pause,
	before_submit: Event,
	submitted: Event,
	started: Event,
	worker_finished: Event,
	caller: Event,
	submit_gate: AsyncGate,
	worker_gate: BlockingGate,
	caller_gate: AsyncGate,
}

struct ReleaseWorkerOnDrop(Arc<AnimationControl>);

struct OpenOnDrop(Arc<BlockingGate>);

struct DatabasePath(PathBuf);

/// Holds every cut a test starts until the test lets them go.
///
/// A cut counts itself once it is on its worker, so the count is of those that
/// were admitted.
#[derive(Default)]
pub(super) struct CutControl {
	started: AtomicUsize,
	gate: Arc<BlockingGate>,
}

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}

task_local! {
	static CUT_CONTROL: Arc<CutControl>;
	static SOURCE_FETCHES: Cell<usize>;
	static ANIMATION_CONTROL: Arc<AnimationControl>;
}

pub(super) fn source_fetched() {
	SOURCE_FETCHES
		.try_with(|fetches| fetches.set(fetches.get().saturating_add(1)))
		.ok();
}

pub(super) fn cut_control() -> Option<Arc<CutControl>> { CUT_CONTROL.try_with(Arc::clone).ok() }

impl CutControl {
	pub(super) fn hold(&self) {
		self.started.fetch_add(1, SeqCst);
		self.gate.wait();
	}
}

pub(super) async fn before_animation_submit() {
	if let Some(control) = animation_control() {
		control.before_submit.signal();
		if control.pause == Pause::BeforeSubmit {
			control.submit_gate.wait().await;
		}
	}
}

pub(super) fn animation_submitted() {
	if let Some(control) = animation_control() {
		control.submitted.signal();
	}
}

pub(super) async fn caller_after_animation() {
	if let Some(control) = animation_control() {
		control.caller.signal();
		if control.pause == Pause::Caller {
			control.caller_gate.wait().await;
		}
	}
}

pub(super) fn animation_control() -> Option<Arc<AnimationControl>> {
	ANIMATION_CONTROL.try_with(Arc::clone).ok()
}

#[implement(Event)]
fn signal(&self) {
	self.count.fetch_add(1, SeqCst);
	self.notify.notify_one();
}

#[implement(Event)]
async fn wait(&self) {
	while self.count.load(SeqCst) == 0 {
		self.notify.notified().await;
	}
}

#[implement(Event)]
fn count(&self) -> usize { self.count.load(SeqCst) }

#[implement(BlockingGate)]
pub(super) fn wait(&self) {
	let state = self.state.lock().expect("gate lock is available");
	let _state = self
		.notify
		.wait_while(state, |state| *state == Gate::Closed)
		.expect("gate lock remains available");
}

#[implement(BlockingGate)]
fn open(&self) {
	*self.state.lock().expect("gate lock is available") = Gate::Open;
	self.notify.notify_all();
}

#[implement(AsyncGate)]
fn new() -> Self { Self(Semaphore::new(0)) }

#[implement(AsyncGate)]
async fn wait(&self) { let _permit = self.0.acquire().await; }

#[implement(AsyncGate)]
fn open(&self) { self.0.close(); }

#[implement(AnimationControl)]
fn new(pause: Pause) -> Arc<Self> {
	Arc::new(Self {
		pause,
		before_submit: Event::default(),
		submitted: Event::default(),
		started: Event::default(),
		worker_finished: Event::default(),
		caller: Event::default(),
		submit_gate: AsyncGate::new(),
		worker_gate: BlockingGate::default(),
		caller_gate: AsyncGate::new(),
	})
}

#[implement(AnimationControl)]
pub(super) fn worker_started(&self) {
	self.started.signal();
	if self.pause == Pause::Worker {
		self.worker_gate.wait();
	}
}

#[implement(AnimationControl)]
pub(super) fn worker_finished(&self) { self.worker_finished.signal(); }

impl Drop for ReleaseWorkerOnDrop {
	fn drop(&mut self) { self.0.worker_gate.open(); }
}

impl Drop for OpenOnDrop {
	fn drop(&mut self) { self.0.open(); }
}

#[tokio::test]
async fn duplicate_waiters_do_not_fetch_before_admission() -> Result {
	let db_path = database_path("duplicate-waiters");
	let services = build_services(&db_path.0).await?;
	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: "source-admission",
	};

	assert!(
		!services
			.media
			.create(&mxc, None, None, Some("text/plain"), SOURCE)
			.await?
	);

	let first_data = services.media.original_metadata(&mxc).await?;
	let cancelled_data = services.media.original_metadata(&mxc).await?;
	let dim = Dim::new(32, 32, None);
	let slots = Arc::clone(&services.media.animated_thumbnail_slots);
	let held = slots
		.clone()
		.acquire_owned()
		.await
		.expect("admission semaphore is open");

	SOURCE_FETCHES
		.scope(Cell::new(0), async {
			let first =
				services
					.media
					.get_thumbnail_generate(&mxc, &dim, Animate::Never, first_data);

			pin_mut!(first);

			assert!(poll!(first.as_mut()).is_pending());

			{
				let cancelled = services.media.get_thumbnail_generate(
					&mxc,
					&dim,
					Animate::Never,
					cancelled_data,
				);

				pin_mut!(cancelled);

				assert!(poll!(cancelled.as_mut()).is_pending());
				assert_eq!(SOURCE_FETCHES.with(Cell::get), 0);
			};

			drop(held);

			let media = first.await?;

			assert_eq!(media.content, SOURCE);
			assert_eq!(SOURCE_FETCHES.with(Cell::get), 1);

			let permit = slots
				.clone()
				.try_acquire_owned()
				.expect("cancelled waiter did not leak admission");

			drop(permit);

			Ok(())
		})
		.await
}

#[tokio::test]
async fn cancelled_active_caller_holds_admission_until_worker_exits() -> Result {
	let db_path = database_path("active-worker");
	let services = build_services(&db_path.0).await?;
	let source = animation(2);
	let first_data = upload(&services, "active-first", &source).await?;
	let second_data = upload(&services, "active-second", &source).await?;
	let control = AnimationControl::new(Pause::Worker);
	let dim = Dim::new(2, 2, None);
	let _release = ReleaseWorkerOnDrop(Arc::clone(&control));
	let test = async {
		let first_mxc = Mxc {
			server_name: services.globals.server_name(),
			media_id: "active-first",
		};

		{
			let first = services.media.get_thumbnail_generate(
				&first_mxc,
				&dim,
				Animate::Never,
				first_data,
			);

			pin_mut!(first);

			select! {
				result = first.as_mut() =>
					panic!("request completed before worker barrier: {}", result.is_ok()),
				() = control.started.wait() => {},
			}
		};

		assert_eq!(SOURCE_FETCHES.with(Cell::get), 1);

		let second_mxc = Mxc {
			server_name: services.globals.server_name(),
			media_id: "active-second",
		};

		let second =
			services
				.media
				.get_thumbnail_generate(&second_mxc, &dim, Animate::Never, second_data);

		pin_mut!(second);

		assert!(poll!(second.as_mut()).is_pending());
		assert_eq!(SOURCE_FETCHES.with(Cell::get), 1);

		control.worker_gate.open();

		timeout(Duration::from_secs(10), second)
			.await
			.expect("next request progresses after worker exit")?;

		assert_eq!(SOURCE_FETCHES.with(Cell::get), 2);

		let slots = Arc::clone(&services.media.animated_thumbnail_slots);
		let permit = slots
			.try_acquire_owned()
			.expect("active cancellation does not leak admission");

		drop(permit);

		Ok(())
	};

	run_controlled(Arc::clone(&control), test).await
}

#[tokio::test]
async fn completed_worker_keeps_admission_while_caller_owns_source() -> Result {
	let db_path = database_path("caller-source");
	let services = build_services(&db_path.0).await?;
	let source = animation(2);
	let first_data = upload(&services, "caller-first", &source).await?;
	let second_data = upload(&services, "caller-second", &source).await?;
	let control = AnimationControl::new(Pause::Caller);
	let dim = Dim::new(2, 2, None);
	let test = async {
		let first_mxc = Mxc {
			server_name: services.globals.server_name(),
			media_id: "caller-first",
		};

		let first =
			services
				.media
				.get_thumbnail_generate(&first_mxc, &dim, Animate::Never, first_data);

		pin_mut!(first);

		select! {
			result = first.as_mut() =>
				panic!("request completed before caller barrier: {}", result.is_ok()),
			() = control.caller.wait() => {},
		}

		assert_eq!(control.worker_finished.count(), 1);
		assert_eq!(SOURCE_FETCHES.with(Cell::get), 1);

		let second_mxc = Mxc {
			server_name: services.globals.server_name(),
			media_id: "caller-second",
		};

		let second =
			services
				.media
				.get_thumbnail_generate(&second_mxc, &dim, Animate::Never, second_data);

		pin_mut!(second);

		assert!(poll!(second.as_mut()).is_pending());
		assert_eq!(SOURCE_FETCHES.with(Cell::get), 1);

		control.caller_gate.open();

		timeout(Duration::from_secs(10), first)
			.await
			.expect("first request leaves caller barrier")?;

		timeout(Duration::from_secs(10), second)
			.await
			.expect("next request progresses after caller returns")?;

		assert_eq!(SOURCE_FETCHES.with(Cell::get), 2);

		let slots = Arc::clone(&services.media.animated_thumbnail_slots);
		let permit = slots
			.try_acquire_owned()
			.expect("caller retention does not leak admission");

		drop(permit);

		Ok(())
	};

	run_controlled(Arc::clone(&control), test).await
}

#[test]
fn cancelled_queued_worker_releases_admission_without_starting() {
	let runtime = Builder::new_current_thread()
		.enable_all()
		.max_blocking_threads(1)
		.build()
		.expect("test runtime builds");

	runtime
		.block_on(queued_worker_cancellation())
		.expect("queued cancellation completes");
}

async fn queued_worker_cancellation() -> Result {
	let db_path = database_path("queued-worker");
	let services = build_services(&db_path.0).await?;
	let source = animation(2);
	let first_data = upload(&services, "queued-first", &source).await?;
	let second_data = upload(&services, "queued-second", &source).await?;
	let control = AnimationControl::new(Pause::BeforeSubmit);
	let dim = Dim::new(2, 2, None);
	let pool_gate = Arc::new(BlockingGate::default());
	let _release = OpenOnDrop(Arc::clone(&pool_gate));
	let test = async {
		let blocker =
			cancel_queued_request(&services, &control, &pool_gate, &dim, first_data).await;

		pool_gate.open();
		blocker.await?;

		assert_eq!(control.started.count(), 0);

		let slots = Arc::clone(&services.media.animated_thumbnail_slots);
		let permit = timeout(Duration::from_secs(10), slots.acquire_owned())
			.await
			.expect("queued cancellation returns admission")
			.expect("admission semaphore is open");

		drop(permit);

		let second_mxc = Mxc {
			server_name: services.globals.server_name(),
			media_id: "queued-second",
		};

		let second =
			services
				.media
				.get_thumbnail_generate(&second_mxc, &dim, Animate::Never, second_data);

		timeout(Duration::from_secs(10), second)
			.await
			.expect("request progresses after queued cancellation")?;

		assert_eq!(SOURCE_FETCHES.with(Cell::get), 2);
		assert_eq!(control.started.count(), 1);
		assert_eq!(control.worker_finished.count(), 1);

		Ok(())
	};

	run_controlled(Arc::clone(&control), test).await
}

async fn cancel_queued_request(
	services: &Services,
	control: &AnimationControl,
	pool_gate: &Arc<BlockingGate>,
	dim: &Dim,
	data: Metadata,
) -> JoinHandle<()> {
	let blocker;

	{
		let mxc = Mxc {
			server_name: services.globals.server_name(),
			media_id: "queued-first",
		};

		let request = services
			.media
			.get_thumbnail_generate(&mxc, dim, Animate::Never, data);

		pin_mut!(request);

		select! {
			result = request.as_mut() =>
				panic!("request completed before submission barrier: {}", result.is_ok()),
			() = control.before_submit.wait() => {},
		}

		assert_eq!(SOURCE_FETCHES.with(Cell::get), 1);

		let (started, start) = oneshot_channel();
		let gate = Arc::clone(pool_gate);

		blocker = Handle::current().spawn_blocking(move || {
			let _sent = started.send(());
			gate.wait();
		});

		start.await.expect("pool blocker starts");
		control.submit_gate.open();

		select! {
			result = request.as_mut() =>
				panic!("queued animation completed before cancellation: {}", result.is_ok()),
			() = control.submitted.wait() => {},
		}
	};

	blocker
}

#[tokio::test]
async fn decode_applies_exif_orientation() -> Result {
	let db_path = database_path("exif-orientation");
	let services = build_services(&db_path.0).await?;

	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: "exif",
	};

	let upright = services
		.media
		.decode(&mxc, &landscape_jpeg(None))?;

	assert_eq!((upright.width(), upright.height()), (4, 2));

	// orientation 6 asks a viewer to turn the stored picture 90 degrees clockwise
	let rotated = services
		.media
		.decode(&mxc, &landscape_jpeg(Some(6)))?;

	assert_eq!((rotated.width(), rotated.height()), (2, 4));

	Ok(())
}

#[test]
fn picture_dim_applies_exif_orientation() {
	let upright = picture_dim(&landscape_jpeg(None));

	assert_eq!((upright.width, upright.height), (4, 2));

	let rotated = picture_dim(&landscape_jpeg(Some(6)));

	assert_eq!((rotated.width, rotated.height), (2, 4));
}

#[test]
fn animation_applies_exif_orientation() -> Result {
	let dim = Dim::new(96, 96, None);
	let upright = encode_frames(&landscape_animation(None), &dim, 2, 1_000)?;

	assert_eq!(gif_dimensions(&upright), (4, 2));

	let rotated = encode_frames(&landscape_animation(Some(6)), &dim, 2, 1_000)?;

	assert_eq!(gif_dimensions(&rotated), (2, 4));

	Ok(())
}

fn landscape_jpeg(orientation: Option<u8>) -> Vec<u8> {
	let buffer = RgbImage::from_pixel(4, 2, Rgb([255, 0, 0]));
	let mut content = Vec::new();
	let mut encoder = JpegEncoder::new(&mut content);

	if let Some(orientation) = orientation {
		encoder
			.set_exif_metadata(exif(orientation))
			.expect("the JPEG encoder takes EXIF");
	}

	encoder
		.write_image(buffer.as_raw(), 4, 2, ExtendedColorType::Rgb8)
		.expect("test picture encodes");

	content
}

/// A little-endian TIFF header whose one IFD holds the orientation tag.
///
/// The tag is 0x0112, a SHORT with one value, and no IFD follows it.
fn exif(orientation: u8) -> Vec<u8> {
	let header = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0";

	[header.as_slice(), &[orientation, 0, 0, 0, 0, 0, 0, 0]].concat()
}

/// Two 4x2 frames in an animated WebP, optionally tagged with an orientation.
///
/// The image crate encodes no animated WebP, so a lossless still's bitstream
/// is wrapped in the container's frame chunks by hand.
fn landscape_animation(orientation: Option<u8>) -> Vec<u8> {
	let still = lossless_webp(&RgbaImage::from_pixel(4, 2, Rgba([255, 0, 0, 255])));

	assert_eq!(&still[12..16], b"VP8L", "the still holds one bitstream chunk");

	// offset, extent less one, a 100 ms duration, alpha blending and no
	// disposal, then the chunk
	let frame = [&[0; 6][..], &u24(3), &u24(1), &u24(100), &[0], &still[12..]].concat();
	let exif_chunk = orientation
		.map(exif)
		.map(|exif| riff_chunk(*b"EXIF", &exif))
		.unwrap_or_default();

	// animation and alpha, and EXIF when the picture is tagged
	let flags = 0x12 | orientation.map_or(0, |_| 0x08);
	let header = [&[flags, 0, 0, 0][..], &u24(3), &u24(1)].concat();
	let chunks = [
		riff_chunk(*b"VP8X", &header),
		riff_chunk(*b"ANIM", &[0; 6]),
		riff_chunk(*b"ANMF", &frame),
		riff_chunk(*b"ANMF", &frame),
		exif_chunk,
	]
	.concat();

	riff_chunk(*b"RIFF", &[b"WEBP".as_slice(), &chunks].concat())
}

fn lossless_webp(buffer: &RgbaImage) -> Vec<u8> {
	let mut content = Vec::new();

	WebPEncoder::new_lossless(&mut content)
		.write_image(buffer.as_raw(), buffer.width(), buffer.height(), ExtendedColorType::Rgba8)
		.expect("test frame encodes");

	content
}

#[expect(
	clippy::little_endian_bytes,
	reason = "the WebP container specifies little-endian 24-bit fields"
)]
fn u24(value: u32) -> [u8; 3] {
	let [low, middle, high, _] = value.to_le_bytes();

	[low, middle, high]
}

#[expect(
	clippy::little_endian_bytes,
	reason = "the RIFF container specifies little-endian chunk sizes"
)]
fn riff_chunk(fourcc: [u8; 4], payload: &[u8]) -> Vec<u8> {
	let len = payload.len();
	let size = u32::try_from(len).expect("test chunk fits");
	let padding = &[0][..len % 2];

	[fourcc.as_slice(), &size.to_le_bytes(), payload, padding].concat()
}

fn gif_dimensions(gif: &[u8]) -> (u32, u32) {
	reader(gif)
		.expect("the animation is a picture")
		.into_dimensions()
		.expect("the animation reads")
}

fn database_path(name: &str) -> DatabasePath {
	DatabasePath(
		temp_dir()
			.join("tuwunel")
			.join(format!("tuwunel-media-admission-{}-{name}", process_id())),
	)
}

async fn build_services(path: &Path) -> Result<Arc<Services>> {
	let path = path.to_string_lossy();
	let raw_config = Figment::new()
		.merge(("server_name", "localhost"))
		.merge(("database_path", path.as_ref()))
		.merge(("media.thumbnail.animated", true))
		.merge(("media.thumbnail.animated_concurrency", 1))
		.merge(("test", ["fresh", "cleanup"]));

	let config = Config::new(&raw_config)?;
	let runtime = Handle::current();
	let logging = Logging {
		subscriber: Arc::new(NoSubscriber::new()),
		reload: LogLevelReloadHandles::default(),
		capture: Arc::new(State::new()),
	};

	let metrics = Metrics::new(Some(&runtime));
	let server =
		Arc::new(Server::new(config, Sources::default(), Some(&runtime), logging, metrics));

	Services::build(server).await
}

fn animation(frames: usize) -> Vec<u8> {
	let buffer = RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255]));
	let mut content = Vec::new();
	let mut encoder = GifEncoder::new(&mut content);

	encoder
		.encode_frames(repeat_with(|| Frame::new(buffer.clone())).take(frames))
		.expect("test animation encodes");

	drop(encoder);

	content
}

async fn upload(services: &Services, media_id: &str, source: &[u8]) -> Result<Metadata> {
	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id,
	};

	assert!(
		services
			.media
			.create(&mxc, None, None, Some("text/plain"), source)
			.await?
	);

	services.media.original_metadata(&mxc).await
}

async fn run_controlled<F>(control: Arc<AnimationControl>, future: F) -> F::Output
where
	F: Future,
{
	SOURCE_FETCHES
		.scope(Cell::new(0), ANIMATION_CONTROL.scope(control, future))
		.await
}
