use super::{
    DecodedFrame, HevcError, Mutex, Picture, Pipeline, Result, SaoMap, WORKER_STACK_BYTES, at,
};

impl Picture<'_> {
    pub(super) fn reconstruct(
        &self,
        workers: usize,
        pool_limit: usize,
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
        // Pictures with fewer CTU rows can use the same pool. The caller's
        // thread limit and any memory budget still bound retained stacks.
        if cached
            .as_ref()
            .is_none_or(|pool| !(workers..=pool_limit).contains(&pool.current_num_threads()))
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
            let index = worker.index();
            if index < workers {
                self.run_lane(index, workers, &pipeline, &output);
            }
        });
        pipeline.finish(sao)
    }
}
