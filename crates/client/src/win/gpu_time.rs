//! Non-blocking D3D11 GPU timestamp ring for measuring actual GPU execution time of D3D11VA
//! decode and video processor blit work without stalling the render thread.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{S_FALSE, S_OK};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_QUERY, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT,
    D3D11_QUERY_DESC, D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, ID3D11Asynchronous,
    ID3D11Device, ID3D11DeviceContext, ID3D11Query,
};
use windows_core::{HRESULT, Interface};

use crate::stats::Stats;

/// Enough in-flight slots to cover several frames of GPU queuing without stalling.
const SLOTS: usize = 8;

struct Slot {
    disjoint: ID3D11Query,
    start: ID3D11Query,
    end: ID3D11Query,
    in_flight: bool,
}

enum QueryPoll<T> {
    Ready(T),
    Pending,
    Failed(HRESULT),
}

/// A small ring of D3D11 disjoint + start/end timestamp queries polled asynchronously with
/// `D3D11_ASYNC_GETDATA_DONOTFLUSH`.
pub struct GpuTimer {
    context: ID3D11DeviceContext,
    slots: Vec<Slot>,
    /// Slot currently inside an open `Begin(disjoint)` .. `End(disjoint)` pair.
    open: Option<usize>,
    /// Closed slots waiting for GPU completion, oldest first.
    in_flight: VecDeque<usize>,
    /// Next slot index to check when allocating a new measurement.
    cursor: usize,
    logged_poll_error: bool,
}

impl GpuTimer {
    /// Creates a ring of D3D11 timestamp queries on `device`. If the driver does not support
    /// timestamp queries, returns a disabled timer so rendering continues normally.
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Self {
        let slots = match create_slots(device) {
            Ok(slots) => slots,
            Err(error) => {
                tracing::debug!("D3D11 GPU timestamp queries unavailable: {error:#}");
                Vec::new()
            }
        };
        Self {
            context: context.clone(),
            slots,
            open: None,
            in_flight: VecDeque::with_capacity(SLOTS),
            cursor: 0,
            logged_poll_error: false,
        }
    }

    /// Starts timing a frame's GPU work on the immediate context. Skips the frame if all ring
    /// slots are still in flight so the render thread never stalls.
    pub fn begin(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        // A prior frame decoded without reaching present (for example, skipped because a newer
        // frame was already waiting): close its disjoint query before opening a new one.
        if self.open.is_some() {
            self.cancel();
        }
        if self.in_flight.len() >= self.slots.len() {
            return;
        }
        let Some(index) = self.next_free_slot() else {
            return;
        };
        let slot = &self.slots[index];
        // SAFETY: COM calls on a live immediate context and queries; `open` ensures balanced
        // Begin/End on `disjoint`.
        unsafe {
            self.context.Begin(&slot.disjoint);
            self.context.End(&slot.start);
        }
        self.open = Some(index);
        self.cursor = (index + 1) % self.slots.len();
    }

    /// Counts the current frame's GPU work from here instead, when its picture waited to be
    /// drawn. Decoding still under way counts, since drawing waits for it.
    pub fn restart(&mut self) {
        let Some(index) = self.open else {
            return;
        };
        // SAFETY: a live context and query; ending a timestamp query again replaces its time.
        unsafe {
            self.context.End(&self.slots[index].start);
        }
    }

    /// Marks the end of the current frame's GPU work and queues the slot for polling. Call
    /// before `Present` flushes the command buffer so the end timestamp executes with the frame
    /// instead of waiting for the next frame's flush.
    pub fn end(&mut self) {
        let Some(index) = self.open.take() else {
            return;
        };
        let slot = &mut self.slots[index];
        // SAFETY: `index` came from `begin`, so `slot.disjoint` has an open Begin.
        unsafe {
            self.context.End(&slot.end);
            self.context.End(&slot.disjoint);
        }
        slot.in_flight = true;
        self.in_flight.push_back(index);
    }

    /// Closes an open disjoint query without recording a sample, for frames that will not be
    /// presented.
    pub fn cancel(&mut self) {
        let Some(index) = self.open.take() else {
            return;
        };
        // SAFETY: `index` came from `begin`, so `disjoint` has an open Begin.
        unsafe {
            self.context.End(&self.slots[index].disjoint);
        }
    }

    /// Polls completed slots without flushing or blocking, recording finished GPU durations into
    /// `stats`. Returns the longest of them.
    pub fn collect(&mut self, now_us: u64, stats: &mut Stats) -> Option<Duration> {
        let mut longest = None;
        while let Some(&index) = self.in_flight.front() {
            let slot = &self.slots[index];
            let disjoint = match poll_query::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>(
                &self.context,
                &slot.disjoint,
            ) {
                QueryPoll::Ready(data) => data,
                QueryPoll::Pending => break,
                QueryPoll::Failed(hr) => {
                    self.drop_failed_slot(hr);
                    continue;
                }
            };
            if disjoint.Disjoint.as_bool() || disjoint.Frequency == 0 {
                self.finish_slot();
                continue;
            }
            let start = match poll_query::<u64>(&self.context, &slot.start) {
                QueryPoll::Ready(ticks) => ticks,
                QueryPoll::Pending => break,
                QueryPoll::Failed(hr) => {
                    self.drop_failed_slot(hr);
                    continue;
                }
            };
            let end = match poll_query::<u64>(&self.context, &slot.end) {
                QueryPoll::Ready(ticks) => ticks,
                QueryPoll::Pending => break,
                QueryPoll::Failed(hr) => {
                    self.drop_failed_slot(hr);
                    continue;
                }
            };
            self.finish_slot();
            let took = stats.record_gpu_ticks(now_us, start, end, disjoint.Frequency, false);
            longest = longest.max(took);
        }
        longest.map(Duration::from_micros)
    }

    fn next_free_slot(&self) -> Option<usize> {
        let len = self.slots.len();
        (0..len)
            .map(|offset| (self.cursor + offset) % len)
            .find(|&index| !self.slots[index].in_flight)
    }

    fn finish_slot(&mut self) {
        if let Some(index) = self.in_flight.pop_front() {
            self.slots[index].in_flight = false;
        }
    }

    fn drop_failed_slot(&mut self, hr: HRESULT) {
        self.finish_slot();
        if !self.logged_poll_error {
            self.logged_poll_error = true;
            tracing::debug!(code = ?hr, "D3D11 GPU timestamp query failed");
        }
    }
}

impl Drop for GpuTimer {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn create_slots(device: &ID3D11Device) -> Result<Vec<Slot>> {
    let mut slots = Vec::with_capacity(SLOTS);
    for _ in 0..SLOTS {
        slots.push(Slot {
            disjoint: create_query(device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            start: create_query(device, D3D11_QUERY_TIMESTAMP)?,
            end: create_query(device, D3D11_QUERY_TIMESTAMP)?,
            in_flight: false,
        });
    }
    Ok(slots)
}

fn create_query(device: &ID3D11Device, query: D3D11_QUERY) -> Result<ID3D11Query> {
    let desc = D3D11_QUERY_DESC {
        Query: query,
        MiscFlags: 0,
    };
    let mut out = None;
    // SAFETY: valid description and out pointer on a live device.
    unsafe { device.CreateQuery(&desc, Some(&mut out)) }
        .context("could not create a D3D11 timestamp query")?;
    out.context("D3D11 returned no timestamp query")
}

fn poll_query<T: Default>(context: &ID3D11DeviceContext, query: &ID3D11Query) -> QueryPoll<T> {
    let mut value = T::default();
    let async_query: &ID3D11Asynchronous = query;
    // SAFETY: `ID3D11DeviceContext::GetData` returns `S_OK` when data is ready, `S_FALSE` when
    // the GPU has not finished yet, or an error HRESULT. The generated `windows` wrapper turns
    // both `S_OK` and `S_FALSE` into `Ok(())`, so call the COM vtable directly to distinguish
    // ready data from pending queries. `value` is sized to `T` and lives across the call.
    let hr = unsafe {
        (Interface::vtable(context).GetData)(
            context.as_raw(),
            async_query.as_raw(),
            (&raw mut value).cast(),
            std::mem::size_of::<T>() as u32,
            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
        )
    };
    if hr == S_OK {
        QueryPoll::Ready(value)
    } else if hr == S_FALSE {
        QueryPoll::Pending
    } else {
        QueryPoll::Failed(hr)
    }
}
