use std::{
    collections::VecDeque,
    iter,
    time::{Duration, Instant},
};

/// Below this lag the session shows typed keys fast enough by itself.
const SLOW: Duration = Duration::from_millis(30);
const MOST_PENDING: usize = 256;
const ESC: u8 = 0x1b;
const BACKSPACE: u8 = 0x08;

/// Shows typed keys before the session shows them, while the session answers
/// slowly, and takes them back if it shows something else.
///
/// Every key that is not predicted starts a new epoch, and the predictions
/// of an epoch show early only once the session has shown one of them, so
/// input that is not shown, like a password, stays hidden. Predictions that
/// the session never shows are forgotten at the first output that does not
/// match them.
#[derive(Debug, Default)]
pub struct Predictor {
    pending: VecDeque<Prediction>,
    epoch: u64,
    confirmed: bool,
    lag: Option<Duration>,
}

#[derive(Debug)]
struct Prediction {
    byte: u8,
    epoch: u64,
    typed_at: Instant,
    displayed: bool,
}

impl Predictor {
    /// Takes keys that go to the session, and gives what to show of them
    /// now. Printable bytes are predicted, except those after an escape in
    /// the same chunk, which belong to an escape sequence or a paste.
    pub fn typed(&mut self, keys: &[u8], now: Instant) -> Vec<u8> {
        let plain = keys
            .iter()
            .position(|&byte| byte == ESC)
            .map_or(keys, |escape| &keys[..escape]);
        let mut screen = Vec::new();
        for &byte in plain {
            if is_printable(byte) && self.pending.len() < MOST_PENDING {
                self.pending.push_back(Prediction {
                    byte,
                    epoch: self.epoch,
                    typed_at: now,
                    displayed: false,
                });
            } else {
                screen.extend(self.end_epoch());
            }
        }
        if plain.len() < keys.len() {
            screen.extend(self.end_epoch());
        }
        screen.extend(self.reveal());

        screen
    }

    /// Takes output of the session, and gives what to show in its place.
    pub fn shown(&mut self, output: &[u8], now: Instant) -> Vec<u8> {
        let echoed = self
            .pending
            .iter()
            .zip(output)
            .take_while(|&(prediction, &byte)| prediction.byte == byte)
            .count();
        let mut screen = Vec::with_capacity(output.len());
        let shown_back: Vec<Prediction> = self.pending.drain(..echoed).collect();
        for prediction in shown_back {
            self.confirm(&prediction, now);
            if !prediction.displayed {
                screen.push(prediction.byte);
            }
        }
        let rest = &output[echoed..];
        if !rest.is_empty() && !self.pending.is_empty() {
            screen.extend(self.take_back());
        }
        screen.extend_from_slice(rest);
        screen.extend(self.reveal());

        screen
    }

    /// Forgets all predictions, and gives what takes those on the screen off
    /// it again.
    pub fn take_back(&mut self) -> Vec<u8> {
        let displayed = self.displayed().len();
        self.pending.clear();
        self.confirmed = false;

        [BACKSPACE, b' ', BACKSPACE]
            .into_iter()
            .flat_map(|byte| iter::repeat_n(byte, displayed))
            .collect()
    }

    /// Gives what the ending epoch can still show.
    fn end_epoch(&mut self) -> Vec<u8> {
        let screen = self.reveal();
        self.epoch += 1;
        self.confirmed = false;

        screen
    }

    fn confirm(&mut self, prediction: &Prediction, now: Instant) {
        let lag = now.saturating_duration_since(prediction.typed_at);
        self.lag = Some(self.lag.map_or(lag, |last| (last * 7 + lag) / 8));
        self.confirmed |= prediction.epoch == self.epoch;
    }

    /// While an epoch is confirmed, all pending predictions belong to it.
    fn reveal(&mut self) -> Vec<u8> {
        if !self.confirmed || !self.is_slow() {
            return Vec::new();
        }

        self.pending
            .iter_mut()
            .filter(|prediction| !prediction.displayed)
            .map(|prediction| {
                prediction.displayed = true;

                prediction.byte
            })
            .collect()
    }

    fn is_slow(&self) -> bool {
        self.lag.is_some_and(|lag| lag >= SLOW)
    }

    fn displayed(&self) -> Vec<u8> {
        self.pending
            .iter()
            .filter(|prediction| prediction.displayed)
            .map(|prediction| prediction.byte)
            .collect()
    }
}

const fn is_printable(byte: u8) -> bool {
    matches!(byte, b' '..=b'~')
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERASE_TWO: &[u8] = b"\x08\x08  \x08\x08";

    /// A predictor and a clock that moves only when told.
    struct Typing {
        predictor: Predictor,
        now: Instant,
    }

    impl Typing {
        fn new() -> Self {
            Self {
                predictor: Predictor::default(),
                now: Instant::now(),
            }
        }

        /// A typing whose session answered slowly and showed `x` back.
        fn confirmed() -> Self {
            let mut typing = Self::new();
            typing.typed(b"x");
            typing.wait(100);
            assert_eq!(typing.shown(b"x"), b"x");

            typing
        }

        fn wait(&mut self, millis: u64) {
            self.now += Duration::from_millis(millis);
        }

        fn typed(&mut self, keys: &[u8]) -> Vec<u8> {
            self.predictor.typed(keys, self.now)
        }

        fn shown(&mut self, output: &[u8]) -> Vec<u8> {
            self.predictor.shown(output, self.now)
        }
    }

    /// Numbers that look random and are the same on every run.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;

            self.0 % limit
        }

        /// Keys whose letters do not repeat within the last 62 typed, so
        /// that the echo of a forgotten prediction cannot pass for a newer
        /// one.
        fn chunk(&mut self, typed: usize) -> Vec<u8> {
            let letters = (b'a'..=b'z').chain(b'A'..=b'Z').chain(b'0'..=b'9');
            let mut next = letters.cycle().skip(typed);
            match self.below(4) {
                0 => b"\r".to_vec(),
                1 => vec![next.next().unwrap(), b'\x7f', b'\r', next.nth(2).unwrap()],
                _ => next.take(1 + self.below(3) as usize).collect(),
            }
        }
    }

    #[test]
    fn a_confirmed_epoch_shows_keys_at_once() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"ab"), b"ab");
        typing.wait(100);
        assert_eq!(typing.shown(b"ab"), b"");
        assert_eq!(typing.typed(b"c"), b"c");
    }

    #[test]
    fn the_first_key_of_an_epoch_is_never_shown_early() {
        let mut typing = Typing::new();
        assert_eq!(typing.typed(b"a"), b"");
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"\x7f"), b"");
        assert_eq!(typing.typed(b"a"), b"");
        assert_eq!(typing.typed(b"b"), b"");
    }

    #[test]
    fn keys_after_enter_stay_hidden_until_shown() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"\r"), b"");
        for key in b"secret" {
            assert_eq!(typing.typed(&[*key]), b"");
        }
        typing.wait(100);
        assert_eq!(typing.shown(b"\r\n"), b"\r\n");
        assert_eq!(typing.typed(b"\r"), b"");
        assert_eq!(typing.shown(b"\r\nok\r\n$ "), b"\r\nok\r\n$ ");
        assert!(typing.predictor.pending.is_empty());
    }

    #[test]
    fn an_echo_of_an_older_epoch_confirms_nothing_newer() {
        let mut typing = Typing::confirmed();
        typing.typed(b"\r");
        assert_eq!(typing.typed(b"s\r"), b"");
        assert_eq!(typing.typed(b"s3"), b"");
        typing.wait(100);
        assert_eq!(typing.shown(b"s"), b"s");
        assert_eq!(typing.typed(b"c"), b"");
        assert_eq!(typing.shown(b"\r\n"), b"\r\n");
    }

    #[test]
    fn a_misprediction_takes_the_displayed_keys_back() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"ab"), b"ab");
        typing.wait(100);
        assert_eq!(typing.shown(b"X"), [ERASE_TWO, b"X"].concat());
        assert!(typing.predictor.pending.is_empty());
        assert_eq!(typing.typed(b"c"), b"");
    }

    #[test]
    fn a_misprediction_after_a_partial_echo_takes_back_the_rest() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"abc"), b"abc");
        typing.wait(100);
        assert_eq!(typing.shown(b"aX"), [ERASE_TWO, b"X"].concat());
    }

    #[test]
    fn a_misprediction_with_nothing_displayed_changes_nothing() {
        let mut typing = Typing::new();
        assert_eq!(typing.typed(b"ab"), b"");
        assert_eq!(typing.shown(b"Xy"), b"Xy");
        assert!(typing.predictor.pending.is_empty());
    }

    #[test]
    fn an_echo_may_come_in_several_parts() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"abc"), b"abc");
        typing.wait(100);
        assert_eq!(typing.shown(b"a"), b"");
        assert_eq!(typing.shown(b"bc"), b"");
        assert_eq!(typing.shown(b"\r\n"), b"\r\n");
    }

    #[test]
    fn hidden_keys_show_after_the_echo_that_confirms_them() {
        let mut typing = Typing::confirmed();
        typing.typed(b"\r");
        assert_eq!(typing.typed(b"abc"), b"");
        typing.wait(100);
        assert_eq!(typing.shown(b"a"), b"abc");
        assert_eq!(typing.shown(b"bc"), b"");
    }

    #[test]
    fn typing_and_echoes_may_interleave() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"a"), b"a");
        typing.wait(50);
        assert_eq!(typing.typed(b"b"), b"b");
        assert_eq!(typing.shown(b"a"), b"");
        typing.wait(50);
        assert_eq!(typing.typed(b"c"), b"c");
        assert_eq!(typing.shown(b"bcd"), b"d");
        assert_eq!(typing.typed(b"e"), b"e");
    }

    #[test]
    fn a_fast_session_gets_no_early_keys() {
        let mut typing = Typing::new();
        for _ in 0..20 {
            assert_eq!(typing.typed(b"ab"), b"");
            typing.wait(5);
            assert_eq!(typing.shown(b"a"), b"a");
            assert_eq!(typing.shown(b"b"), b"b");
        }
    }

    #[test]
    fn a_session_that_gets_fast_stops_early_keys() {
        let mut typing = Typing::confirmed();
        for _ in 0..30 {
            typing.typed(b"a");
            typing.wait(1);
            typing.shown(b"a");
        }
        assert_eq!(typing.typed(b"b"), b"");
    }

    #[test]
    fn keys_beyond_the_bound_are_not_predicted() {
        let mut typing = Typing::confirmed();
        let many = vec![b'a'; MOST_PENDING + 10];
        assert_eq!(typing.typed(&many), &many[..MOST_PENDING]);
        assert_eq!(typing.typed(b"b"), b"");
        typing.wait(100);
        assert_eq!(typing.shown(&many), &many[MOST_PENDING..]);
        assert_eq!(typing.shown(b"b"), b"b");
        assert!(typing.predictor.pending.is_empty());
    }

    #[test]
    fn escape_sequences_are_not_predicted() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"\x1b[A"), b"");
        assert!(typing.predictor.pending.is_empty());
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"ab\x1b[200~cd"), b"ab");
        assert_eq!(typing.predictor.pending.len(), 2);
    }

    #[test]
    fn taking_back_erases_the_displayed_keys_and_starts_over() {
        let mut typing = Typing::confirmed();
        assert_eq!(typing.typed(b"ab"), b"ab");
        assert_eq!(typing.predictor.take_back(), ERASE_TWO);
        assert_eq!(typing.typed(b"c"), b"");
        assert_eq!(Predictor::default().take_back(), b"");
    }

    #[test]
    fn the_screen_is_the_echo_plus_displayed_keys() {
        let mut dice = Dice(0x5eed);
        for _ in 0..200 {
            let mut typing = Typing::new();
            let (mut typed, mut echoed, mut screen) = (Vec::new(), 0, Vec::new());
            for _ in 0..100 {
                typing.wait(dice.below(80));
                if dice.below(2) == 0 && typed.len() - echoed < 40 {
                    let chunk = dice.chunk(typed.len());
                    screen.extend(typing.typed(&chunk));
                    typed.extend(chunk);
                } else {
                    let end = echoed + dice.below((typed.len() - echoed + 1) as u64) as usize;
                    screen.extend(typing.shown(&typed[echoed..end]));
                    echoed = end;
                }
                let expected = [&typed[..echoed], &typing.predictor.displayed()].concat();
                assert_eq!(screen, expected);
            }
            screen.extend(typing.shown(&typed[echoed..]));
            assert_eq!(screen, typed);
        }
    }
}
