//! Persistent native PulseAudio protocol connection to PipeWire's pipewire-pulse service.
//!
//! Every write checks the saved device identity, channel map, mute state and last applied values.
//! A server reconnect changes the connection generation, so reused sink indices cannot inherit an
//! old lease. Reads and writes use the same connection on the volume worker; no fade frame starts
//! wpctl/pactl or a new audio connection. We never change mute, channel balance or the default sink.

use crate::volume::{OutputVolumeSnapshot, OutputVolumeValue};
use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::context::{Context, FlagSet, State};
use pulse::mainloop::standard::Mainloop;
use pulse::operation::{Operation, State as OperationState};
use pulse::time::MicroSeconds;
use pulse::volume::{ChannelVolumes, Volume};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const REQUEST_TIMEOUT: Duration = Duration::from_millis(750);
const RECONNECT_DELAY: Duration = Duration::from_secs(5);
static GENERATION: AtomicU32 = AtomicU32::new(1);

struct Audio {
    context: Context,
    mainloop: Mainloop,
    generation: u32,
}

impl Audio {
    fn connect() -> Result<Self, String> {
        let mainloop = Mainloop::new().ok_or("Cannot create PulseAudio mainloop")?;
        let mut context = Context::new(&mainloop, "VoiceKey output volume")
            .ok_or("Cannot create PulseAudio context")?;
        context.connect(None, FlagSet::NOAUTOSPAWN, None)
            .map_err(|error| format!("Cannot connect to pipewire-pulse: {error}"))?;
        let mut audio = Self {
            context,
            mainloop,
            generation: GENERATION.fetch_add(1, Ordering::Relaxed),
        };
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        while audio.context.get_state() != State::Ready {
            audio.pump(deadline)?;
        }
        Ok(audio)
    }

    fn pump(&mut self, deadline: Instant) -> Result<(), String> {
        if matches!(self.context.get_state(), State::Failed | State::Terminated) {
            return Err(format!("PulseAudio connection closed: {}", self.context.errno()));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("PulseAudio request timed out".into());
        }
        // Bounded blocking poll handles disconnects without spinning or hanging shutdown forever.
        let timeout = remaining.as_micros().min(10_000) as u64;
        self.mainloop.prepare(Some(MicroSeconds(timeout)))
            .map_err(|error| format!("PulseAudio prepare: {error}"))?;
        self.mainloop.poll().map_err(|error| format!("PulseAudio poll: {error}"))?;
        self.mainloop.dispatch().map_err(|error| format!("PulseAudio dispatch: {error}"))?;
        Ok(())
    }

    fn complete<F: ?Sized>(&mut self, operation: &mut Operation<F>) -> bool {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        while operation.get_state() == OperationState::Running {
            if let Err(error) = self.pump(deadline) {
                eprintln!("VoiceKey output volume: {error}");
                operation.cancel();
                // An interrupted write has unknown ownership. Disconnecting invalidates all saved
                // native IDs before a later request can acquire a new lease.
                self.context.disconnect();
                return false;
            }
        }
        operation.get_state() == OperationState::Done
    }

    fn defaults(&mut self) -> Option<(Option<String>, Option<String>)> {
        if self.context.get_state() != State::Ready {
            return None;
        }
        let result = Rc::new(RefCell::new(None));
        let received = result.clone();
        let mut operation = self.context.introspect().get_server_info(move |info| {
            *received.borrow_mut() = Some((
                info.default_sink_name.as_ref().map(|name| name.to_string()),
                info.default_source_name.as_ref().map(|name| name.to_string()),
            ));
        });
        if !self.complete(&mut operation) {
            return None;
        }
        let value = result.borrow_mut().take();
        value
    }

    fn sink(&mut self, name: Option<&str>, index: Option<u32>) -> Option<OutputVolumeSnapshot> {
        if self.context.get_state() != State::Ready {
            return None;
        }
        let result = Rc::new(RefCell::new(None));
        let received = result.clone();
        let generation = self.generation;
        let callback = move |entry: ListResult<&pulse::context::introspect::SinkInfo<'_>>| {
            if let ListResult::Item(info) = entry {
                let Some(name) = info.name.as_ref() else { return };
                if !info.volume.is_valid() || !info.channel_map.is_valid() || info.volume.len() == 0
                    || info.volume.len() != info.channel_map.len() {
                    return;
                }
                // PipeWire exposes a lifetime-specific serial when available, in addition to its
                // stable node name. The sink index and connection generation remain mandatory.
                let serial = info.proplist.get_str("object.serial").unwrap_or_default();
                let device_id = format!("{name}\0{serial}");
                let values = info.volume.get().iter().zip(info.channel_map.get())
                    .map(|(value, position)| OutputVolumeValue {
                        element: *position as u32,
                        value: value.0 as f32 / Volume::NORMAL.0 as f32,
                    }).collect();
                *received.borrow_mut() = Some(OutputVolumeSnapshot {
                    device_id,
                    native_id: ((generation as u64) << 32) | info.index as u64,
                    muted: Some(info.mute),
                    values,
                });
            }
        };
        let introspector = self.context.introspect();
        let mut operation = if let Some(name) = name {
            introspector.get_sink_info_by_name(name, callback)
        } else {
            introspector.get_sink_info_by_index(index?, callback)
        };
        if !self.complete(&mut operation) {
            return None;
        }
        let value = result.borrow_mut().take();
        value
    }

    fn default_snapshot(&mut self) -> Option<OutputVolumeSnapshot> {
        let (sink, _) = self.defaults()?;
        self.sink(Some(&sink?), None)
    }

    fn snapshot(&mut self, expected: &OutputVolumeSnapshot) -> Option<OutputVolumeSnapshot> {
        if expected.native_id >> 32 != self.generation as u64 {
            return None;
        }
        let current = self.sink(None, Some(expected.native_id as u32))?;
        current.same_device(expected).then_some(current)
    }

    fn write(&mut self, desired: &OutputVolumeSnapshot, expected: &OutputVolumeSnapshot) -> Option<OutputVolumeSnapshot> {
        if !desired.same_device(expected) || desired.values.is_empty()
            || desired.values.len() != expected.values.len()
            || desired.values.iter().map(|value| value.element).ne(expected.values.iter().map(|value| value.element)) {
            return None;
        }
        let current = self.snapshot(expected)?;
        if !current.matches(expected) {
            return None;
        }
        let mut volumes = ChannelVolumes::default();
        volumes.set_len(desired.values.len().try_into().ok()?);
        for (volume, value) in volumes.get_mut().iter_mut().zip(&desired.values) {
            let raw = value.value * Volume::NORMAL.0 as f32;
            if !raw.is_finite() || raw < 0.0 || raw > u32::MAX as f32 {
                return None;
            }
            *volume = Volume(raw.round() as u32);
        }
        if !volumes.is_valid() {
            return None;
        }
        let success = Rc::new(RefCell::new(false));
        let received = success.clone();
        let mut operation = self.context.introspect().set_sink_volume_by_index(
            expected.native_id as u32,
            &volumes,
            Some(Box::new(move |ok| *received.borrow_mut() = ok)),
        );
        if !self.complete(&mut operation) || !*success.borrow() {
            return None;
        }
        let actual = self.snapshot(expected)?;
        // As on macOS/Windows, a successful write owns its actual readback, including hardware
        // quantization. Subsequent ticks compare against this value and yield to manual changes.
        let same_channels = actual.values.iter().map(|value| value.element)
            .eq(expected.values.iter().map(|value| value.element));
        (actual.muted == expected.muted && same_channels).then_some(actual)
    }

    fn capabilities(&mut self) -> (bool, bool) {
        let Some((sink, source)) = self.defaults() else { return (false, false) };
        let output = sink.as_deref().and_then(|name| self.sink(Some(name), None)).is_some();
        let Some(source) = source else { return (false, output) };
        let available = Rc::new(RefCell::new(false));
        let received = available.clone();
        let mut operation = self.context.introspect().get_source_info_by_name(&source, move |entry| {
            if let ListResult::Item(info) = entry {
                *received.borrow_mut() = info.sample_spec.is_valid();
            }
        });
        let completed = self.complete(&mut operation);
        let input = completed && *available.borrow();
        (input, output)
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.context.disconnect();
    }
}

#[derive(Default)]
struct Connection {
    audio: Option<Audio>,
    retry_after: Option<Instant>,
}

thread_local! {
    static CONNECTION: RefCell<Connection> = RefCell::new(Connection::default());
}

fn with_audio<T>(action: impl FnOnce(&mut Audio) -> Option<T>) -> Option<T> {
    CONNECTION.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.audio.as_ref().is_some_and(|audio| audio.context.get_state() != State::Ready) {
            slot.audio = None;
        }
        if slot.audio.is_none() {
            if slot.retry_after.is_some_and(|deadline| Instant::now() < deadline) {
                return None;
            }
            match Audio::connect() {
                Ok(audio) => {
                    slot.audio = Some(audio);
                    slot.retry_after = None;
                }
                Err(error) => {
                    eprintln!("VoiceKey output volume: {error}");
                    slot.retry_after = Some(Instant::now() + RECONNECT_DELAY);
                    return None;
                }
            }
        }
        action(slot.audio.as_mut()?)
    })
}

pub(crate) fn output_volume_default() -> Option<OutputVolumeSnapshot> {
    with_audio(Audio::default_snapshot)
}

pub(crate) fn output_volume_for(expected: &OutputVolumeSnapshot) -> Option<OutputVolumeSnapshot> {
    with_audio(|audio| audio.snapshot(expected))
}

pub(crate) fn output_volume_write(desired: &OutputVolumeSnapshot, expected: &OutputVolumeSnapshot) -> Option<OutputVolumeSnapshot> {
    with_audio(|audio| audio.write(desired, expected))
}

pub(super) fn capabilities() -> (bool, bool) {
    with_audio(|audio| Some(audio.capabilities())).unwrap_or((false, false))
}
