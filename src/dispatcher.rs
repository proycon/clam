use crate::BackgroundServiceState;
use crate::config::ServiceConfig;
use crate::job::{Job, JobId, JobMaster};
use crate::project::ProjectKey;
use crate::state::ServiceState;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;
use tracing::debug;

/// The dispatcher is CLAM's job manager
/// It spawns jobs, in parallel, and monitors their execution
/// It also handles project creation/deletion
pub struct Dispatcher {
    state: Arc<ServiceState>,
    receiver: Receiver<Message>,
}

#[derive(Debug)]
/// A message to the dispatcher (by a service or by the dispatcher to itself)
pub enum Message {
    /// Submit a job to the queue
    SubmitJob(Job, oneshot::Sender<ResponseMessage>),

    /// Forcibly stop a job, by job ID, discarding its results
    CancelJob(JobId, Option<oneshot::Sender<ResponseMessage>>),

    StartedJob {
        id: JobId,
        pid: u32,
    },

    /// Finish a job, this is sent by a job monitor thread to the dispatcher
    FinishJob {
        id: JobId,
        exitstatus: i32,
        /// stdout
        output: String,
        /// stderr
        error: String,
    },

    /// Fail a job, this is sent by a job monitor thread to the dispatcher
    FailStartJob {
        id: JobId,
        error: String,
    },

    /// Status message (matching a specific stderr pattern)
    StatusLog(JobId, String),

    /// This message indicates that a background service is done loading and ready to be used
    Up(JobId),

    /// Poll job status
    PollJob(JobId, oneshot::Sender<ResponseMessage>),

    /// Checks the queue for new jobs and spawns them, will be send after SubmitJob
    StartJobs,

    /// Checks background services and unloads services that are not used
    CheckBackgroundServices,
}

#[derive(Debug)]
pub enum ResponseMessage {
    JobSubmitted,
    JobStopped,
    JobFinished {
        id: JobId,
        exitstatus: i32,
        /// stdout
        output: String,
        /// stderr
        error: String,
    },
    // Job is running, encapsulating the job so status can be extracted
    JobRunning(Job),
    // Job is pending execution
    JobPending,
    JobStarted,
    // For example when a job failed to start or was cancelled
    JobError(String),
    // Job was cancelled
    JobCancelled,
}

impl Dispatcher {
    pub fn new(config: ServiceConfig) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        Self {
            state: Arc::new(ServiceState::new(config, sender)),
            receiver: receiver,
        }
    }

    pub fn state(&self) -> Arc<ServiceState> {
        self.state.clone()
    }

    pub fn associate_project_with_job(
        &self,
        projectkey: ProjectKey,
        job: &Job,
    ) -> Result<(), &'static str> {
        // this job is for a project, add it the project map
        if let Ok(mut project_job_map) = self.state.project_job_map.write() {
            // check if a job is already associated, don't allow running two jobs for the same project and user combination
            if let Some(job_id) = project_job_map.get(&projectkey) {
                if job_id != job.id() {
                    let mut already_exists = false;
                    if let Ok(jobs) = self.state.running_jobs.read() {
                        if jobs.contains_key(&job_id) {
                            already_exists = true;
                        }
                    }
                    if let Ok(jobs) = self.state.pending_jobs.read() {
                        if jobs.iter().any(|j| j.id() == job_id) {
                            already_exists = true;
                        }
                    }
                    if already_exists {
                        return Err(
                            "A job is already running for this project, refusing to start another one!",
                        );
                    }
                }
            }
            debug!(
                "Associated project {:?} (for user {} and endpoint #{}) with job {}",
                projectkey.name(),
                projectkey.user(),
                projectkey.endpoint_index() + 1,
                job.id(),
            );
            project_job_map.insert(projectkey, *job.id());
            Ok(())
        } else {
            panic!("project map poisoned");
        }
    }

    pub fn associate_background_service_with_job(
        &self,
        index: usize,
        job: &Job,
    ) -> Result<(), String> {
        if let Ok(mut bgservicestate_map) = self.state.bgservicestate_map.write() {
            match bgservicestate_map.get(index) {
                Some(BackgroundServiceState::Down)
                | Some(BackgroundServiceState::Failed { .. }) => {
                    bgservicestate_map[index] = BackgroundServiceState::Loading {
                        start_time: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap()
                            .as_secs() as usize,
                        job: *job.id(),
                    };
                    debug!(
                        "Associated background service #{} with job {} and state Loading",
                        index + 1,
                        job.id(),
                    );
                }
                Some(BackgroundServiceState::Up { .. })
                | Some(BackgroundServiceState::Loading { .. })
                | Some(BackgroundServiceState::Terminating { .. }) => {
                    return Err(format!(
                        "Background service #{} already up, loading or still terminating, refusing to start twice!",
                        index + 1
                    ));
                }
                None => unreachable!("No such background service"),
            }
            Ok(())
        } else {
            panic!("bgservice map poisoned");
        }
    }

    /// Non-blocking function that spawns a new thread for the dispatcher
    pub fn spawn(self) {
        // spawn a clock/ticker thread to send signals at regular intervals to the dispatcher thread
        let state = self.state();
        let checkbackgroundservices_interval = self
            .state()
            .config()
            .dispatcher()
            .checkbackgroundservices_interval();
        let mut counter = 0;
        let mut counter2 = 0;
        tokio::task::spawn(async move {
            loop {
                counter += 1;
                counter2 += 1;
                if let Ok(sender) = state.sender.read() {
                    if let Err(e) = sender.send(Message::StartJobs) {
                        eprintln!("ERROR: Ticker send failed: {}", e);
                        break;
                    }
                    if counter >= checkbackgroundservices_interval {
                        counter = 0;
                        if let Err(e) = sender.send(Message::CheckBackgroundServices) {
                            eprintln!("ERROR: Ticker send failed: {}", e);
                            break;
                        }
                    }
                    // clean up expired OIDC sessions every 10 minutes
                    if counter2 >= 600 {
                        counter2 = 0;
                        if state.openidconfig.is_some() {
                            if let Ok(mut session_map) = state.openid_session_map.write() {
                                let now = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap()
                                    .as_secs() as usize;
                                session_map.retain(|_, session| now < session.expiration());
                            }
                        }
                    }
                }
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            }
        });
        // MAYBE TODO: consider thread::spawn instead?
        tokio::task::spawn_blocking(move || {
            loop {
                // there should be no long-running blocking tasks in this loop!
                match self.receiver.recv() {
                    Ok(Message::SubmitJob(job, responsechannel)) => {
                        if let Some(projectkey) = job.projectkey() {
                            // this job is for a project, register the association
                            if let Err(e) = self.associate_project_with_job(projectkey, &job) {
                                let _ = responsechannel.send(ResponseMessage::JobError(e.into()));
                                continue;
                            }
                        } else if let JobMaster::BackgroundService(index) = job.master() {
                            // this job is for a background service, register the association
                            if let Err(e) = self.associate_background_service_with_job(*index, &job)
                            {
                                let _ = responsechannel.send(ResponseMessage::JobError(e));
                                continue;
                            }
                        }

                        //Note: it it not the task of the dispatcher at this point to schedule background services, that is the task of the caller that sent SubmitJob

                        // add job to pending jobs
                        if let Ok(mut jobs) = self.state.pending_jobs.write() {
                            debug!("job {} submitted", job.id());
                            jobs.push_back(job);
                            let _ = responsechannel.send(ResponseMessage::JobSubmitted);
                            self.send(Message::StartJobs);
                        } else {
                            panic!("running job lock poisoned!");
                        }
                    }
                    Ok(Message::CancelJob(job_id, responsechannel)) => {
                        //we only send the kill signal here, the actual cleanup will be picked up by FinishJob
                        //the job may be either running or pending
                        let mut found = false;
                        if let Ok(jobs) = self.state.running_jobs.read() {
                            if let Some(job) = jobs.get(&job_id) {
                                debug!("cancelling job {:?}", job);
                                job.kill();
                                found = true;
                            }
                        }
                        if !found {
                            if let Ok(mut jobs) = self.state.pending_jobs.write() {
                                jobs.retain_mut(|job| {
                                    if job.id() != &job_id {
                                        true
                                    } else {
                                        found = true;
                                        false
                                    }
                                });
                            }
                        }
                        if let Some(responsechannel) = responsechannel {
                            if found {
                                let _ = responsechannel.send(ResponseMessage::JobCancelled);
                            } else {
                                let _ = responsechannel.send(ResponseMessage::JobError(
                                    "No such job running or pending".to_string(),
                                ));
                            }
                        }
                    }
                    Ok(Message::StartJobs) => self.start_jobs(),
                    Ok(Message::StartedJob { id, pid }) => {
                        if let Ok(mut jobs) = self.state.running_jobs.write() {
                            if let Some(job) = jobs.get_mut(&id) {
                                job.set_pid(pid);

                                //this is a background service, update itds state
                                if let JobMaster::BackgroundService(index) = job.master() {
                                    let bgservice = self.state.background_service(*index);
                                    if bgservice.up_pattern().is_none() {
                                        //background service does not define an output cue we can use to determine it's ready, so we consider it ready now it's been started
                                        if let Ok(mut bgservicestate_map) =
                                            self.state.bgservicestate_map.write()
                                        {
                                            bgservicestate_map[*index] =
                                                BackgroundServiceState::Up {
                                                    last_used_time: SystemTime::now()
                                                        .duration_since(UNIX_EPOCH)
                                                        .unwrap()
                                                        .as_secs()
                                                        as usize,
                                                    job: *job.id(),
                                                }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok(Message::PollJob(job_id, responsechannel)) => {
                        if let (Ok(running_jobs), Ok(done_jobs)) =
                            (self.state.running_jobs.read(), self.state.done_jobs.read())
                        {
                            if let Some(job) = running_jobs.get(&job_id) {
                                let _ =
                                    responsechannel.send(ResponseMessage::JobRunning(job.clone()));
                            } else if let Some(job) = done_jobs.get(&job_id) {
                                if let Some(exitstatus) = job.exitstatus() {
                                    //debug!("polled job {:?}: finished", job_id);
                                    let _ = responsechannel.send(ResponseMessage::JobFinished {
                                        id: *job.id(),
                                        exitstatus: *exitstatus,
                                        output: job.output().as_ref().cloned().unwrap_or_default(),
                                        error: job.error().as_ref().cloned().unwrap_or_default(),
                                    });
                                } else {
                                    //debug!("polled job {:?}: job error", job_id);
                                    let _ =
                                        responsechannel.send(ResponseMessage::JobError(format!(
                                            "Job failed to start: {}",
                                            job.error().as_deref().unwrap_or_default()
                                        )));
                                }
                            } else {
                                let mut pending = false;
                                if let Ok(pending_jobs) = self.state.pending_jobs.read() {
                                    //MAYBE TODO: this scales poorly to huge numbers of pending jobs
                                    for pending_job in pending_jobs.iter() {
                                        if *pending_job.id() == job_id {
                                            pending = true;
                                            break;
                                        }
                                    }
                                }
                                if pending {
                                    //debug!("...pending");
                                    let _ = responsechannel.send(ResponseMessage::JobPending);
                                } else {
                                    //debug!("polled job {:?}: job error", job_id);
                                    let _ = responsechannel.send(ResponseMessage::JobError(
                                        "Job was cancelled before starting".to_string(),
                                    ));
                                }
                            }
                        }
                    }
                    Ok(Message::FinishJob {
                        id,
                        exitstatus,
                        output,
                        error,
                    }) => {
                        if let (Ok(mut running_jobs), Ok(mut done_jobs)) = (
                            self.state.running_jobs.write(),
                            self.state.done_jobs.write(),
                        ) {
                            if let Some(mut job) = running_jobs.remove(&id) {
                                job.set_output(output);
                                job.set_exitstatus(exitstatus);
                                debug!("finishing job #{}: {:?}", running_jobs.len() + 1, job);
                                let failed = exitstatus != 0;
                                // if this was a background service, mark it as down now
                                if let JobMaster::BackgroundService(bgservice_index) = *job.master()
                                {
                                    job.set_error(error.clone());
                                    if let Ok(mut bgservicestate_map) =
                                        self.state.bgservicestate_map.write()
                                    {
                                        bgservicestate_map[bgservice_index] = if !failed {
                                            BackgroundServiceState::Down
                                        } else {
                                            BackgroundServiceState::Failed { errormsg: error }
                                        };
                                        debug!(
                                            "Job {} finished, background service #{} is now {:?}",
                                            job.id(),
                                            bgservice_index + 1,
                                            bgservicestate_map[bgservice_index]
                                        );
                                    }
                                    //cancel all running jobs or pending jobs that depend on this background service
                                    for (job_id, job) in running_jobs.iter() {
                                        if job.background_services().contains(&bgservice_index) {
                                            self.state.send(Message::CancelJob(*job_id, None));
                                        }
                                    }
                                    if let Ok(pending_jobs) = self.state.pending_jobs.read() {
                                        for job in pending_jobs.iter() {
                                            if job.background_services().contains(&bgservice_index)
                                            {
                                                self.state
                                                    .send(Message::CancelJob(*job.id(), None));
                                            }
                                        }
                                    }
                                } else {
                                    job.set_error(error);
                                }
                                done_jobs.insert(id, job);
                            } else {
                                eprintln!("Warning: Job not found: {}", id);
                            }
                        }
                    }
                    Ok(Message::FailStartJob { id, error }) => {
                        if let (Ok(mut running_jobs), Ok(mut done_jobs)) = (
                            self.state.running_jobs.write(),
                            self.state.done_jobs.write(),
                        ) {
                            if let Some(mut job) = running_jobs.remove(&id) {
                                debug!(
                                    "failed to start job #{} {:?}: {}",
                                    running_jobs.len() + 1,
                                    job,
                                    error
                                );
                                // if this was a background service, mark it as failed now
                                if let JobMaster::BackgroundService(bgservice_index) = *job.master()
                                {
                                    job.set_error(error.clone());
                                    if let Ok(mut bgservicestate_map) =
                                        self.state.bgservicestate_map.write()
                                    {
                                        bgservicestate_map[bgservice_index] =
                                            BackgroundServiceState::Failed { errormsg: error };
                                        debug!(
                                            "Job {} failed to start, background service #{} is now {:?}",
                                            job.id(),
                                            bgservice_index + 1,
                                            bgservicestate_map[bgservice_index]
                                        );
                                    }
                                } else {
                                    job.set_error(error.clone());
                                }
                                done_jobs.insert(id, job);
                            } else {
                                eprintln!("Warning: Job not found: {}", id);
                            }
                        }
                    }
                    Ok(Message::StatusLog(job_id, message)) => {
                        if let Ok(mut running_jobs) = self.state.running_jobs.write() {
                            running_jobs.entry(job_id).and_modify(|job| {
                                job.log(message.as_str());
                                debug!("status update for job {}: {}", job_id, message.as_str(),);

                                // convert any mentioned percentage into a progress number (0-100)
                                if let Some(progress_pattern) =
                                    self.state.config().progress_pattern()
                                {
                                    for (_, [percentage]) in progress_pattern
                                        .captures_iter(message.as_str())
                                        .map(|c| c.extract())
                                    {
                                        if let Ok(progress) = percentage.parse() {
                                            job.set_progress(progress);
                                        }
                                    }
                                }
                            });
                        }
                        //MAYBE TODO: also check done_jobs in case of race conditions?
                    }
                    Ok(Message::Up(job_id)) => {
                        //job is a background service that has finished loading and now up and ready to receive connections
                        //we adapt the background service state in the map
                        if let Ok(mut running_jobs) = self.state.running_jobs.write() {
                            running_jobs.entry(job_id).and_modify(|job| {
                                job.mark_ready(); //this ensures we only receive this signal once
                                if let JobMaster::BackgroundService(index) = job.master() {
                                    //mark the entire background service as up
                                    if let Ok(mut bgservicestate_map) =
                                        self.state.bgservicestate_map.write()
                                    {
                                        debug!(
                                            "background service #{} (job {}), signaled it is up!",
                                            *index + 1,
                                            job_id
                                        );
                                        bgservicestate_map[*index] = BackgroundServiceState::Up {
                                            last_used_time: SystemTime::now()
                                                .duration_since(UNIX_EPOCH)
                                                .unwrap()
                                                .as_secs()
                                                as usize,
                                            job: *job.id(),
                                        }
                                    }
                                }
                            });
                        }
                    }
                    Ok(Message::CheckBackgroundServices) => {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap()
                            .as_secs() as usize;
                        if let Ok(mut bgservicestate_map) = self.state.bgservicestate_map.write() {
                            'outer: for (i, state) in bgservicestate_map.iter_mut().enumerate() {
                                if let Some(unload_time) =
                                    *self.state.background_service(i).unload_time()
                                {
                                    if let BackgroundServiceState::Up {
                                        last_used_time,
                                        job,
                                    } = state
                                    {
                                        if *last_used_time + unload_time >= now {
                                            if let Ok(jobs) = self.state.running_jobs.read() {
                                                //verify the background service is not still in use by a running job
                                                for (_, job) in jobs.iter() {
                                                    if job.background_services().contains(&i) {
                                                        //still in use! update timestamp
                                                        *last_used_time = now;
                                                        continue 'outer;
                                                    }
                                                }

                                                if let Some(job) = jobs.get(&job) {
                                                    debug!("unloading background job {:?}", job);
                                                    job.kill();
                                                }
                                            }
                                            debug!(
                                                "background service #{} (job {}), is terminating!",
                                                i + 1,
                                                *job
                                            );
                                            *state =
                                                BackgroundServiceState::Terminating { job: *job }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("Corresponding sender died: {:?}", e);
                        break;
                    }
                }
            }
            debug!("dispatcher died");
        });
    }

    pub fn send(&self, message: Message) {
        if let Ok(sender) = self.state.sender.read() {
            if let Err(e) = sender.send(message) {
                eprintln!("ERROR: Dispatcher send failed: {}", e)
            }
        }
    }

    // start all pendings jobs (if any, and up until a maximum of running jobs)
    // there should be no long-running blocking tasks in this loop!
    pub fn start_jobs(&self) {
        let mut postpone_jobs = Vec::new(); //holds jobs that will be postponed until next call (e.g. because they are waiting for background services)
        loop {
            let running_job_count = if let Ok(running_jobs) = self.state.running_jobs.read() {
                running_jobs.len()
            } else {
                panic!("running job lock poisoned!");
            };

            if running_job_count < self.state().config.dispatcher().max_running_jobs() {
                let have_pending_jobs = if let Ok(pending_jobs) = self.state.pending_jobs.read() {
                    !pending_jobs.is_empty()
                } else {
                    panic!("pending job lock poisoned!")
                };

                if have_pending_jobs {
                    if let (Ok(mut running_jobs), Ok(mut pending_jobs), Ok(dispatcherchannel)) = (
                        self.state.running_jobs.write(),
                        self.state.pending_jobs.write(),
                        self.state.sender.read(),
                    ) {
                        if let Some(job) = pending_jobs.pop_front() {
                            if self.background_services_up(&job) {
                                //run the job in a monitoring thread
                                debug!(
                                    "start_jobs: starting job #{}: {:?}",
                                    running_job_count + 1,
                                    job
                                );
                                job.clone().spawn(dispatcherchannel.clone()); //the sender sends back to the dispatcher channel, we discard the joinhandle, the process will be *detached*
                                // even if a job fails to start, it's temporarily added to running_jobs, the cleanup happens when handling Message::FailStartJob
                                running_jobs.insert(*job.id(), job);
                            } else {
                                postpone_jobs.push(job);
                            }
                        }
                    }
                } else {
                    //no jobs left
                    break;
                }
            } else {
                //maximum reached... start_jobs will be retriggered periodically to give the queue a chance to clear (from the clock/ticker thread)
                break;
            }
        }

        //add postponed jobs back to the front of the queue
        if !postpone_jobs.is_empty() {
            if let Ok(mut pending_jobs) = self.state.pending_jobs.write() {
                postpone_jobs.reverse();
                for job in postpone_jobs {
                    pending_jobs.push_front(job);
                }
            }
        }
    }

    /// Checks whether all background service dependencies are up, and if so, updates their last used timestamp.
    /// If there are no background services, this always returns true immediately.
    pub fn background_services_up(&self, job: &Job) -> bool {
        if job.background_services().is_empty() {
            //bail out early and cheaply if we don't rely on any background services
            return true;
        }
        if let Ok(mut bgservicestate_map) = self.state.bgservicestate_map.write() {
            for bgservice_index in job.background_services().iter() {
                if let Some(BackgroundServiceState::Up { last_used_time, .. }) =
                    bgservicestate_map.get_mut(*bgservice_index)
                {
                    *last_used_time = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as usize;
                } else {
                    return false;
                }
            }
        } else {
            panic!("bgservicestate_map lock poisoned");
        }
        true
    }

    /// Checks whether a background service is up, and if so, updates its last used timestamp
    pub fn background_service_up(&self, bgservice_index: usize) -> bool {
        if let Ok(mut bgservicestate_map) = self.state.bgservicestate_map.write() {
            if let Some(BackgroundServiceState::Up { last_used_time, .. }) =
                bgservicestate_map.get_mut(bgservice_index)
            {
                *last_used_time = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as usize;
                true
            } else {
                false
            }
        } else {
            panic!("bgservicestate_map lock poisoned");
        }
    }
}
