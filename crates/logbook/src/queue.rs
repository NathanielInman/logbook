//! The transcript queue's rules, without the processes: what a report, a
//! look at Switchyard or a restart does to each job. The daemon does the
//! work and tells this what happened.
//!
//! A job fails only on something that says it failed. A busy Switchyard, a
//! missed answer or a report that came late is not that: the job waits, or
//! the later word counts.

use logbook_core::model::{Job, JobState};
use logbook_core::paths;
use std::path::Path;

/// Looks at Switchyard in a row that found no answer, or no such task,
/// before the run counts as gone.
const MISSES: u32 = 10;
/// Looks that found the task idle, with no word from the worker and never
/// having seen it busy, before the run counts as ended.
const IDLES: u32 = 4;

/// The run that is out, with Switchyard or as the daemon's child.
#[derive(Debug, Clone, PartialEq)]
struct Out {
    id: u64,
    seen_busy: bool,
    idles: u32,
    misses: u32,
}

/// What a look at Switchyard found.
#[derive(Debug, Clone, PartialEq)]
pub enum Saw {
    /// No answer, or no such task, and how to say so.
    Nothing(String),
    /// Queued or running, and what it waits for.
    Busy(Option<String>),
    /// Not running, with the task's message.
    Idle(Option<String>),
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    pub dir: String,
    pub ok: bool,
    /// The run it ended, when it was the one out.
    pub run: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Queue {
    jobs: Vec<Job>,
    out: Option<Out>,
    ids: u64,
    /// Nothing starts before this (Unix seconds): Switchyard was busy.
    not_before: f64,
}

fn at(a: &str, b: &str) -> bool {
    paths::same(Path::new(a), Path::new(b))
}

impl Queue {
    /// The queue as it was saved: nothing is out any more. A folder that is
    /// not there (a drive not mounted yet) keeps its job, to retry.
    pub fn load(jobs: Vec<Job>, exists: impl Fn(&str) -> bool) -> Queue {
        let jobs = jobs
            .into_iter()
            .map(|mut j| {
                if !exists(&j.dir) {
                    j.state = JobState::Failed;
                    j.error = Some("its folder is not there (is the drive mounted?)".into());
                } else if j.state == JobState::Running {
                    j.state = JobState::Queued;
                }
                j
            })
            .collect();
        Queue {
            jobs,
            ..Default::default()
        }
    }

    pub fn jobs(&self) -> &[Job] {
        &self.jobs
    }

    /// The jobs as they are saved: a run does not outlive the daemon.
    pub fn saved(&self) -> Vec<Job> {
        self.jobs
            .iter()
            .map(|j| Job {
                dir: j.dir.clone(),
                state: match j.state {
                    JobState::Running => JobState::Queued,
                    s => s,
                },
                error: j.error.clone(),
                queued_at: j.queued_at,
                ..Default::default()
            })
            .collect()
    }

    pub fn running(&self) -> Option<&Job> {
        self.jobs.iter().find(|j| j.state == JobState::Running)
    }

    /// When a job that waits may start, while one does and nothing is out.
    pub fn waits_until(&self) -> Option<f64> {
        (self.out.is_none() && self.jobs.iter().any(|j| j.state == JobState::Queued))
            .then_some(self.not_before)
    }

    /// Adds a meeting, or a failed one again. False when it is in the queue
    /// already.
    pub fn enqueue(&mut self, dir: &str, now: f64) -> bool {
        let job = Job {
            dir: dir.to_string(),
            queued_at: now,
            ..Default::default()
        };
        match self.jobs.iter_mut().find(|j| at(&j.dir, dir)) {
            Some(j) if j.state == JobState::Failed => *j = job,
            Some(_) => return false,
            None => self.jobs.push(job),
        }
        true
    }

    /// Takes the next job to start, when nothing is out.
    pub fn next(&mut self, now: f64) -> Option<(u64, String)> {
        if self.out.is_some() || now < self.not_before {
            return None;
        }
        let j = self.jobs.iter_mut().find(|j| j.state == JobState::Queued)?;
        j.state = JobState::Running;
        j.error = None;
        j.behind = None;
        self.ids += 1;
        self.out = Some(Out {
            id: self.ids,
            seen_busy: false,
            idles: 0,
            misses: 0,
        });
        Some((self.ids, j.dir.clone()))
    }

    /// Whether run `id` is still the one out.
    pub fn is_out(&self, id: u64) -> bool {
        self.out.as_ref().is_some_and(|o| o.id == id)
    }

    /// The run that is out, its folder and how it runs.
    pub fn out(&self) -> Option<(u64, &Job)> {
        Some((self.out.as_ref()?.id, self.running()?))
    }

    fn job(&mut self, id: u64) -> Option<&mut Job> {
        if !self.is_out(id) {
            return None;
        }
        self.jobs.iter_mut().find(|j| j.state == JobState::Running)
    }

    /// Run `id` is on its way through `runner`.
    pub fn began(&mut self, id: u64, runner: &str) {
        if let Some(j) = self.job(id) {
            j.runner = Some(runner.into());
            // A fast worker may have reported already.
            if runner == "switchyard" && j.started.is_none() {
                j.behind = Some("Switchyard".into());
            }
        }
    }

    /// Run `id` could not start yet: it waits, and so does the rest.
    pub fn put_back(&mut self, id: u64, behind: &str, until: f64) {
        if let Some(j) = self.job(id) {
            j.state = JobState::Queued;
            j.runner = None;
            j.behind = Some(behind.into());
            self.out = None;
            self.not_before = until;
        }
    }

    /// Run `id` ended, as seen from outside the worker.
    pub fn end(&mut self, id: u64, ok: bool, error: Option<String>) -> Option<Ended> {
        let dir = self.job(id)?.dir.clone();
        self.close(&dir, ok, error)
    }

    fn close(&mut self, dir: &str, ok: bool, error: Option<String>) -> Option<Ended> {
        let i = self.jobs.iter().position(|j| at(&j.dir, dir))?;
        let running = self.jobs[i].state == JobState::Running;
        let run = if running {
            self.out.take().map(|o| o.id)
        } else {
            None
        };
        let dir = self.jobs[i].dir.clone();
        if ok {
            self.jobs.remove(i);
        } else {
            let j = &mut self.jobs[i];
            j.state = JobState::Failed;
            j.error = Some(error.unwrap_or_else(|| "the transcriber failed".into()));
            j.behind = None;
        }
        Some(Ended { dir, ok, run })
    }

    /// A worker says it is done. A transcript made is made, whatever the job
    /// was thought to be doing: a run from before a restart, one given up
    /// for lost, or one from a terminal. A failure only fails its own run.
    pub fn report(&mut self, dir: &str, ok: bool, error: Option<String>) -> Option<Ended> {
        let j = self.jobs.iter().find(|j| at(&j.dir, dir))?;
        if !ok && j.state != JobState::Running {
            return None;
        }
        self.close(dir, ok, error)
    }

    /// Takes a worker's progress. Returns whether it was the running job's.
    pub fn progress(&mut self, dir: &str, done: (u32, u32), secs: (f64, f64), now: f64) -> bool {
        let Some(j) = self
            .jobs
            .iter_mut()
            .find(|j| j.state == JobState::Running && at(&j.dir, dir))
        else {
            return false;
        };
        (j.done, j.total) = done;
        (j.done_secs, j.total_secs) = secs;
        j.behind = None;
        j.started.get_or_insert(now);
        true
    }

    /// Takes a look at Switchyard for run `id`. `made` says whether the
    /// transcript was written since the job was queued.
    pub fn look(&mut self, id: u64, saw: Saw, made: bool) -> Option<Ended> {
        if !self.is_out(id) {
            return None;
        }
        let o = self.out.as_mut()?;
        match saw {
            Saw::Nothing(why) => {
                o.misses += 1;
                if o.misses < MISSES {
                    return None;
                }
                self.end(id, made, Some(why))
            }
            Saw::Busy(behind) => {
                o.seen_busy = true;
                o.misses = 0;
                let j = self.job(id)?;
                j.behind = behind;
                None
            }
            Saw::Idle(message) => {
                o.misses = 0;
                o.idles += 1;
                if !o.seen_busy && o.idles < IDLES {
                    return None;
                }
                // It ended and the worker never said so.
                self.end(
                    id,
                    made,
                    Some(message.unwrap_or_else(|| {
                        "the Switchyard task failed; its log has the details".into()
                    })),
                )
            }
        }
    }

    /// Drops jobs that wait or failed whose transcript was made after all.
    pub fn settle(&mut self, made: impl Fn(&Job) -> bool) -> bool {
        let before = self.jobs.len();
        self.jobs
            .retain(|j| j.state == JobState::Running || !made(j));
        self.jobs.len() < before
    }

    /// Drops a job that is not running.
    pub fn forget(&mut self, dir: &str) -> bool {
        let before = self.jobs.len();
        self.jobs
            .retain(|j| j.state == JobState::Running || !at(&j.dir, dir));
        self.jobs.len() < before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(dirs: &[&str]) -> Queue {
        let mut q = Queue::default();
        for d in dirs {
            assert!(q.enqueue(d, 100.0));
        }
        q
    }

    fn state(q: &Queue, dir: &str) -> Option<JobState> {
        q.jobs().iter().find(|j| j.dir == dir).map(|j| j.state)
    }

    #[test]
    fn one_runs_at_a_time() {
        let mut q = queue(&["/a", "/b"]);
        assert!(!q.enqueue("/a", 101.0), "queued already");
        let (id, dir) = q.next(101.0).unwrap();
        assert_eq!(dir, "/a");
        assert_eq!(q.next(101.0), None);
        q.began(id, "direct");
        let e = q.report("/a", true, None).unwrap();
        assert_eq!((e.ok, e.run), (true, Some(id)));
        assert_eq!(state(&q, "/a"), None);
        assert_eq!(q.next(102.0).unwrap().1, "/b");
    }

    #[test]
    fn a_busy_switchyard_fails_nothing() {
        let mut q = queue(&["/a", "/b"]);
        let (id, _) = q.next(101.0).unwrap();
        q.put_back(id, "Switchyard", 104.0);
        assert_eq!(state(&q, "/a"), Some(JobState::Queued));
        assert_eq!(state(&q, "/b"), Some(JobState::Queued));
        assert_eq!(q.waits_until(), Some(104.0));
        assert_eq!(q.next(103.0), None);
        assert_eq!(q.next(104.0).unwrap().1, "/a");
        // What the first try says later is not about this one.
        q.put_back(id, "late", 999.0);
        assert_eq!(state(&q, "/a"), Some(JobState::Running));
    }

    #[test]
    fn a_missed_answer_fails_nothing_and_many_do() {
        let mut q = queue(&["/a"]);
        let (id, _) = q.next(101.0).unwrap();
        q.began(id, "switchyard");
        for _ in 0..MISSES - 1 {
            assert_eq!(q.look(id, Saw::Nothing("gone".into()), false), None);
        }
        assert_eq!(
            q.look(id, Saw::Busy(Some("det33 build".into())), false),
            None
        );
        assert_eq!(q.jobs()[0].behind.as_deref(), Some("det33 build"));
        for _ in 0..MISSES - 1 {
            assert_eq!(q.look(id, Saw::Nothing("gone".into()), false), None);
        }
        let e = q.look(id, Saw::Nothing("gone".into()), false).unwrap();
        assert!(!e.ok);
        assert_eq!(q.jobs()[0].error.as_deref(), Some("gone"));
        // The worker was there all along.
        assert!(q.report("/a", true, None).unwrap().ok);
        assert!(q.jobs().is_empty());
    }

    #[test]
    fn a_task_that_ends_without_a_word() {
        let mut q = queue(&["/a", "/b", "/c"]);
        // Seen busy: the next idle look ends it.
        let (id, _) = q.next(101.0).unwrap();
        q.look(id, Saw::Busy(None), false);
        let e = q
            .look(id, Saw::Idle(Some("out of memory".into())), false)
            .unwrap();
        assert!(!e.ok);
        assert_eq!(q.jobs()[0].error.as_deref(), Some("out of memory"));
        // Over between two looks: it does not stay running for good.
        let (id, _) = q.next(102.0).unwrap();
        for _ in 0..IDLES - 1 {
            assert_eq!(q.look(id, Saw::Idle(None), true), None);
        }
        let e = q.look(id, Saw::Idle(None), true).unwrap();
        assert_eq!((e.dir.as_str(), e.ok), ("/b", true));
        // A look that started before that run ended is not about the next.
        let (next, _) = q.next(103.0).unwrap();
        assert_eq!(q.look(id, Saw::Idle(None), false), None);
        assert!(q.is_out(next));
    }

    #[test]
    fn a_restart_keeps_every_job_and_takes_the_old_workers_word() {
        let mut q = queue(&["/a", "/gone"]);
        q.next(101.0).unwrap();
        let saved = q.saved();
        assert!(saved.iter().all(|j| j.state == JobState::Queued));
        let mut q = Queue::load(saved, |d| d != "/gone");
        assert_eq!(state(&q, "/a"), Some(JobState::Queued));
        assert_eq!(state(&q, "/gone"), Some(JobState::Failed));
        assert_eq!(q.saved().len(), 2);
        // The run from before the restart fails: the new one goes ahead.
        assert_eq!(q.report("/a", false, Some("x".into())), None);
        assert!(q.report("/a", true, None).unwrap().ok);
        assert_eq!(state(&q, "/a"), None);
    }

    #[test]
    fn a_failure_is_kept_until_it_is_retried() {
        let mut q = queue(&["/a"]);
        let (id, _) = q.next(101.0).unwrap();
        assert!(!q.forget("/a"), "running");
        assert!(!q.end(id, false, Some("no".into())).unwrap().ok);
        assert_eq!(state(&q, "/a"), Some(JobState::Failed));
        assert_eq!(q.next(102.0), None);
        assert!(q.enqueue("/a", 103.0));
        assert_eq!(q.jobs()[0].queued_at, 103.0);
        assert!(q.forget("/a"));
    }

    #[test]
    fn settles_what_was_made_meanwhile() {
        let mut q = queue(&["/a", "/b"]);
        q.next(101.0).unwrap();
        assert!(q.settle(|_| true));
        assert_eq!(q.jobs().len(), 1);
        assert_eq!(state(&q, "/a"), Some(JobState::Running));
    }

    #[test]
    fn progress_is_the_running_jobs() {
        let mut q = queue(&["/a", "/b"]);
        let (id, _) = q.next(101.0).unwrap();
        q.began(id, "switchyard");
        assert!(q.progress("/a", (1, 3), (10.0, 30.0), 105.0));
        assert!(!q.progress("/b", (1, 3), (10.0, 30.0), 105.0));
        let j = q.running().unwrap();
        assert_eq!(
            (j.done, j.started, j.behind.as_deref()),
            (1, Some(105.0), None)
        );
        // A late look does not say it waits again without a reason.
        q.look(id, Saw::Busy(None), false);
        assert_eq!(q.running().unwrap().behind, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_report_through_a_symlink_is_about_the_same_meeting() {
        let root = std::env::temp_dir().join(format!("logbook-queue-{}", std::process::id()));
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut q = queue(&[link.to_str().unwrap()]);
        q.next(101.0).unwrap();
        assert!(q.progress(real.to_str().unwrap(), (0, 1), (0.0, 1.0), 102.0));
        assert!(q.report(real.to_str().unwrap(), true, None).is_some());
        let _ = std::fs::remove_dir_all(&root);
    }
}
