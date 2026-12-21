//! Alert sound.
//!
//! The alert volume and the output device stay under the user's system settings: the app asks
//! `afplay` to play the system sound and never holds the audio device itself.

use std::io;

use super::exec::Runner;

/// The system sound Meeting Shield plays when an alert appears.
pub const ALERT_SOUND: &str = "/System/Library/Sounds/Glass.aiff";

/// The exact program and arguments [`play_alert`] starts.
pub fn alert_command() -> (&'static str, Vec<String>) {
    ("/usr/bin/afplay", vec![ALERT_SOUND.to_owned()])
}

/// Plays the alert sound without blocking the caller.
pub fn play_alert(runner: &dyn Runner) -> io::Result<()> {
    let (program, args) = alert_command();
    runner.spawn_detached(program, &args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingRunner {
        spawned: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl Runner for RecordingRunner {
        fn run(&self, _program: &str, _args: &[String]) -> io::Result<super::super::exec::Output> {
            unreachable!("the alert sound never runs a blocking command")
        }

        fn spawn_detached(&self, program: &str, args: &[String]) -> io::Result<()> {
            self.spawned
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            Ok(())
        }
    }

    #[test]
    fn plays_the_system_glass_sound() {
        let runner = RecordingRunner::default();
        play_alert(&runner).unwrap();

        let spawned = runner.spawned.lock().unwrap();
        assert_eq!(
            spawned.as_slice(),
            [(
                "/usr/bin/afplay".to_owned(),
                vec!["/System/Library/Sounds/Glass.aiff".to_owned()]
            )]
        );
    }
}
