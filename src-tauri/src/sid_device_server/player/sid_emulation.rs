// Copyright (C) 2026 Wilfred Bos
// Licensed under the GNU GPL v3 license. See the LICENSE file for the terms and conditions.

use std::time::Instant;

use resid::{Sid, chip_model, sampling_method};
use thread_priority::{ThreadPriority, set_current_thread_priority};

use super::audio_renderer::{Config, SidWrite};

const SCRATCH_SAMPLES: usize = 8_192;
const PARALLEL_MIN_CYCLES: u32 = 2_000;

/// Share of a batch's real time that rendering may take before the chips are split over more threads.
const MAX_RENDER_LOAD: f64 = 0.7;
/// Two groups are merged when the projected load stays below this share of real time.
const MERGE_RENDER_LOAD: f64 = 0.5;

const VOICE_MASK_DEFAULT: u32 = 0x07;
const VOICE_MASK_DIGIBOOST: u32 = 0x0f;

struct Chip {
    sid: Sid,
    model: chip_model,
    index: usize,
    is_last: bool,
    scratch: Vec<i16>,
    output: Vec<i16>,
    event_sample_lengths: Vec<usize>,
}

struct ParallelRenderer {
    pool: rayon::ThreadPool,
    groups: usize,
}

pub(super) struct SidEmulation {
    chips: Vec<Chip>,
    parallel: Option<ParallelRenderer>,
    max_threads: usize,
    clock: u32,
    sampling_method: sampling_method,
}

impl SidEmulation {
    pub(super) fn new() -> Self {
        Self {
            chips: Vec::new(),
            parallel: None,
            max_threads: std::thread::available_parallelism().map_or(1, usize::from),
            clock: 0,
            sampling_method: sampling_method::SAMPLE_RESAMPLE,
        }
    }

    fn configure_parallel(&mut self, sid_count: usize) {
        let groups = sid_count.min(self.max_threads);

        if groups <= 1 {
            self.parallel = None;
            return;
        }

        // The calling thread renders one group itself, so the pool needs one worker less.
        let workers = groups - 1;

        // Start with all groups; rendering measures the load and merges groups when fewer threads suffice.
        if let Some(parallel) = &mut self.parallel
            && parallel.pool.current_num_threads() == workers
        {
            parallel.groups = groups;
            return;
        }

        self.parallel = match rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|i| format!("sid-render-{i}"))
            .start_handler(|_| {
                let _ = set_current_thread_priority(ThreadPriority::Max);
            })
            .build()
        {
            Ok(pool) => Some(ParallelRenderer { pool, groups }),
            Err(error) => {
                println!("Cannot create SID render pool: {error}; using sequential rendering");
                None
            }
        };
    }

    pub(super) fn configure(&mut self, config: &Config) {
        let count = config.sid_count as usize;
        self.configure_parallel(count);
        self.clock = config.clock;
        self.sampling_method = config.sampling_method.clone();

        let models = config.chip_models.iter().take(count);
        let total = models.len();
        self.chips = models
            .enumerate()
            .map(|(index, model)| Chip::new(index, index + 1 == total, model, config))
            .collect();
    }

    pub(super) fn apply_changes(&mut self, config: &Config) {
        if self.clock != config.clock || self.sampling_method != config.sampling_method {
            self.clock = config.clock;
            self.sampling_method = config.sampling_method.clone();
            for chip in &mut self.chips {
                chip.set_sampling_parameters(config);
            }
        }

        for (chip, model) in self.chips.iter_mut().zip(&config.chip_models) {
            if chip.model != *model {
                chip.set_model(model, config);
            }
        }
    }

    pub(super) fn read(&mut self, index: usize, reg: u32) -> u8 {
        self.chips[index].sid.read(reg) as u8
    }

    pub(super) fn set_digiboost(&mut self, config: &Config) {
        for (chip, model) in self.chips.iter_mut().zip(&config.chip_models) {
            if *model == chip_model::MOS8580 {
                chip.sid.set_voice_mask(if config.digiboost { VOICE_MASK_DIGIBOOST } else { VOICE_MASK_DEFAULT });
                chip.sid.input(if config.digiboost { i16::MIN } else { 0 });
            }
        }
    }

    pub(super) fn set_filter_bias(&mut self, config: &Config) {
        for (chip, model) in self.chips.iter_mut().zip(&config.chip_models) {
            if *model == chip_model::MOS6581 {
                chip.sid.adjust_filter_bias(config.filter_bias_6581);
            }
        }
    }

    pub(super) fn set_sampling_frequency(&mut self, frequency: u32) {
        for chip in &mut self.chips {
            chip.sid.adjust_sampling_frequency(frequency as f64);
        }
    }

    pub(super) fn render(&mut self, events: &[SidWrite], total_cycles: u32) {
        match &mut self.parallel {
            Some(parallel) if total_cycles >= PARALLEL_MIN_CYCLES => {
                let start = Instant::now();
                parallel.render(&mut self.chips, events);
                let load = start.elapsed().as_secs_f64() * f64::from(self.clock) / f64::from(total_cycles);
                parallel.adapt_groups(load, self.chips.len());
            }
            _ => render_group(&mut self.chips, events),
        }
    }

    pub(super) fn is_parallel(&self) -> bool {
        self.parallel.is_some()
    }

    pub(super) fn sample_count(&self) -> usize {
        self.chips.first().map_or(0, |chip| chip.output.len())
    }

    pub(super) fn samples(&self, index: usize) -> &[i16] {
        &self.chips[index].output
    }

    pub(super) fn event_sample_lengths(&self) -> &[usize] {
        self.chips.first().map_or(&[], |chip| &chip.event_sample_lengths)
    }
}

fn render_group(chips: &mut [Chip], events: &[SidWrite]) {
    for chip in chips {
        chip.render(events);
    }
}

impl ParallelRenderer {
    fn render(&self, chips: &mut [Chip], events: &[SidWrite]) {
        if self.groups <= 1 {
            render_group(chips, events);
            return;
        }

        let mut groups = chips.chunks_mut(chips.len().div_ceil(self.groups));
        let first = groups.next();
        self.pool.in_place_scope(|scope| {
            for chips in groups {
                scope.spawn(move |_| render_group(chips, events));
            }
            // The calling thread does its share instead of idling while it waits.
            if let Some(chips) = first {
                render_group(chips, events);
            }
        });
    }

    /// Uses as few threads as the measured load allows: every woken thread runs cold after idling
    /// between batches, which costs more CPU time than the hand-off itself.
    fn adapt_groups(&mut self, load: f64, chip_count: usize) {
        let load_per_chip = load / chip_count.div_ceil(self.groups) as f64;

        if load > MAX_RENDER_LOAD {
            let chips_per_group = ((MAX_RENDER_LOAD / load_per_chip) as usize).max(1);
            self.groups = chip_count.div_ceil(chips_per_group).min(self.pool.current_num_threads() + 1);
        } else if self.groups > 1 {
            let merged_load = load_per_chip * chip_count.div_ceil(self.groups - 1) as f64;
            if merged_load < MERGE_RENDER_LOAD {
                self.groups -= 1;
            }
        }
    }
}

impl Chip {
    fn new(index: usize, is_last: bool, model: &chip_model, config: &Config) -> Self {
        let mut chip = Self {
            sid: Sid::new(),
            model: model.clone(),
            index,
            is_last,
            scratch: vec![0; SCRATCH_SAMPLES],
            output: Vec::new(),
            event_sample_lengths: Vec::new(),
        };
        chip.sid.enable_filter(true);
        chip.set_sampling_parameters(config);
        chip.set_model(model, config);
        chip
    }

    fn set_sampling_parameters(&mut self, config: &Config) {
        let _ = self.sid.set_sampling_parameters(
            config.clock as f64,
            config.sampling_method.clone(),
            config.sample_rate as f64,
        );
    }

    fn set_model(&mut self, model: &chip_model, config: &Config) {
        self.model = model.clone();
        let sid = &mut self.sid;
        sid.set_chip_model(model.clone());
        sid.reset();
        sid.adjust_filter_bias(if *model == chip_model::MOS6581 { config.filter_bias_6581 } else { 0.0 });

        let boost = *model == chip_model::MOS8580 && config.digiboost;
        sid.set_voice_mask(if boost { VOICE_MASK_DIGIBOOST } else { VOICE_MASK_DEFAULT });
        sid.input(if boost { i16::MIN } else { 0 });
        sid.clock_delta(0xffff);
    }

    fn is_event_for_this_sid(&self, event: &SidWrite) -> bool {
        let is_fm_opl_register = (0x200..0x300).contains(&event.reg);
        if event.is_delay() || is_fm_opl_register {
            return false;
        }
        let target = usize::from(event.reg >> 5);
        if self.is_last { target >= self.index } else { target == self.index }
    }

    fn render(&mut self, events: &[SidWrite]) {
        self.output.clear();
        self.event_sample_lengths.clear();
        for event in events {
            let start = self.output.len();
            let mut cycles = u32::from(event.cycles);
            while cycles != 0 {
                let (length, remaining) = self.sid.sample(cycles, &mut self.scratch, 1);
                self.output.extend_from_slice(&self.scratch[..length]);
                cycles = remaining;
            }
            if self.is_event_for_this_sid(event) {
                self.sid.write(u32::from(event.reg & 0x1f), u32::from(event.data));
            }
            self.event_sample_lengths.push(self.output.len() - start);
        }
    }
}
