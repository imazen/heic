use super::{AtomicBool, Border, DecodedFrame, HevcError, Ordering, Picture, Result, SaoMap, at};
use super::{Mutex, PoisonError, WORKER_STACK_BYTES};

struct Pipeline {
    borders: Vec<Border>,
    stopped: AtomicBool,
    failure: Mutex<Option<whereat::At<HevcError>>>,
}

impl Pipeline {
    fn new(rows: usize, columns: usize, workers: usize) -> Result<Self> {
        let count = (rows - 1).min(workers + 1);
        let mut borders = Vec::new();
        borders
            .try_reserve_exact(count)
            .map_err(|_| at!(HevcError::AllocationFailed))?;
        for _ in 0..count {
            borders.push(Border::new(columns)?);
        }
        Ok(Self {
            borders,
            stopped: AtomicBool::new(false),
            failure: Mutex::new(None),
        })
    }

    fn border(&self, row: usize) -> &Border {
        &self.borders[row % self.borders.len()]
    }

    fn stop(&self) {
        if !self.stopped.swap(true, Ordering::Relaxed) {
            for border in &self.borders {
                border.close();
            }
        }
    }

    fn record_failure(&self, error: whereat::At<HevcError>) {
        let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        if failure.is_none() || matches!(error.error(), HevcError::Cancelled(_)) {
            *failure = Some(error);
        }
    }
}

// Any lane that exits before finishing its rows must wake all consumers,
// including consumers waiting for a future row in a reused border slot.
struct Lane<'a>(Option<&'a Pipeline>);

impl Drop for Lane<'_> {
    fn drop(&mut self) {
        if let Some(pipeline) = self.0 {
            pipeline.stop();
        }
    }
}

impl Picture<'_> {
    pub(super) fn reconstruct(
        &self,
        workers: usize,
        frame: &mut DecodedFrame,
    ) -> Result<Option<SaoMap>> {
        static POOL: Mutex<Option<rayon::ThreadPool>> = Mutex::new(None);

        // A concurrent request or a reentrant Stop callback uses the ordered
        // decoder while the dedicated pool is busy.
        let mut cached = match POOL.try_lock() {
            Ok(cached) => cached,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
        };
        if cached
            .as_ref()
            .is_none_or(|pool| pool.current_num_threads() != workers)
        {
            *cached = None;
            *cached = Some(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(workers)
                    .stack_size(WORKER_STACK_BYTES)
                    .build()
                    .map_err(|_| at!(HevcError::AllocationFailed))?,
            );
        }
        let pool = cached.as_ref().unwrap();
        let rows = self.geometry.rows;
        let columns = self.geometry.columns;
        let mut sao = SaoMap::new(columns as u32, rows as u32)?;
        let pipeline = Pipeline::new(rows, columns, workers)?;
        let output = Mutex::new((frame, &mut sao));

        // Each lane owns every workers-th row. With workers + 1 border slots,
        // row r reuses the slot for r - workers - 1. Its consumer was row
        // r - workers, already finished by this same lane. We still wait for
        // the expected row number because the consumer may arrive first.
        pool.broadcast(|worker| {
            let mut lane = Lane(Some(&pipeline));
            for row in (worker.index()..rows).step_by(workers) {
                if pipeline.stopped.load(Ordering::Relaxed) {
                    return;
                }
                let north = row.checked_sub(1).map(|above| pipeline.border(above));
                let outgoing = (row + 1 < rows).then(|| pipeline.border(row));
                if let Some(border) = outgoing {
                    border.begin_row(row);
                }
                let strip = match self.reconstruct_row(row, north, outgoing, &pipeline.stopped) {
                    Ok(strip) => strip,
                    Err(error) => {
                        // Record the decoding error before waking consumers.
                        pipeline.record_failure(error);
                        return;
                    }
                };
                let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
                let (frame, sao) = &mut *output;
                strip.assemble(row, frame, sao);
            }
            lane.0 = None;
        });
        let failure = pipeline
            .failure
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        failure.map_or(Ok(Some(sao)), Err)
    }
}
