//! What the server does on its own while a Run goes on: its ticks, its
//! sweeps, and a database answer that never arrives.

mod converged;
mod lost_answer;
mod step_pod_sweep;
mod tick_isolation;
