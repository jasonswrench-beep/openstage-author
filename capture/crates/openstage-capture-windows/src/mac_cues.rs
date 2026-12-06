// SPDX-License-Identifier: Apache-2.0
//! Playing the cue sounds on a Mac, with the Mac's own sound player (AVAudioPlayer).
//!
//! Each sound is made once as a small WAV file in memory, exactly as on Windows, and given to a player that is kept
//! for as long as the cues are, so a sound keeps playing after `play` returns. Unproven until the owner has heard it.

use objc2::rc::Retained;
use objc2::AllocAnyThread;
use objc2_avf_audio::AVAudioPlayer;
use objc2_foundation::NSData;
use openstage_capture::cues::{render, to_wav, Cue, CuePlayer};

pub struct MacCues {
    players: Vec<(Cue, Option<Retained<AVAudioPlayer>>, u64)>,
}

impl MacCues {
    pub fn new(volume: u8) -> Self {
        let players = Cue::ALL
            .iter()
            .map(|cue| {
                let data = NSData::with_bytes(&to_wav(&render(*cue, volume)));
                let player = unsafe { AVAudioPlayer::initWithData_error(AVAudioPlayer::alloc(), &data) }.ok();
                if let Some(player) = &player {
                    unsafe { player.prepareToPlay() };
                }
                (*cue, player, cue.duration_ms())
            })
            .collect();
        Self { players }
    }
}

impl CuePlayer for MacCues {
    fn play(&self, cue: Cue) -> u64 {
        let Some((_, Some(player), ms)) = self.players.iter().find(|(c, _, _)| *c == cue) else { return 0 };
        // A cue that cannot be heard must not stop a recording: stay quiet and say 0.
        unsafe {
            player.stop();
            player.setCurrentTime(0.0);
            if player.play() {
                *ms
            } else {
                0
            }
        }
    }
}
