use core::time::Duration;

/// Флаг `clock_nanosleep`, с которым срок задан моментом часов.
pub const TIMER_ABSTIME: u64 = 1;

pub const GRND_NONBLOCK: u64 = 0x1;
pub const GRND_RANDOM: u64 = 0x2;
pub const GRND_INSECURE: u64 = 0x4;

/// Предел байтов, которые `getrandom` записывает за один вызов.
pub const GETRANDOM_BYTES_MAX: u64 = 256;

const CLOCK_REALTIME: u64 = 0;
const CLOCK_MONOTONIC: u64 = 1;
const CLOCK_MONOTONIC_RAW: u64 = 4;
const CLOCK_REALTIME_COARSE: u64 = 5;
const CLOCK_MONOTONIC_COARSE: u64 = 6;
const CLOCK_BOOTTIME: u64 = 7;

const WORD_BYTES: usize = size_of::<i64>();

const NANOSECONDS_PER_SECOND: u32 = 1_000_000_000;
const NANOSECONDS_PER_MICROSECOND: u32 = 1_000;

/// Часы Linux, на чтение которых отвечает обработчик.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    Monotonic,
    Realtime,
}

/// `struct timespec` гостя.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Timespec {
    pub seconds: i64,
    pub nanoseconds: i64,
}

/// `struct timeval` гостя.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Timeval {
    pub seconds: i64,
    pub microseconds: i64,
}

impl Clock {
    /// Часы по идентификатору Linux. `None` - идентификатор неизвестен.
    pub const fn from_id(id: u64) -> Option<Self> {
        match id {
            CLOCK_REALTIME | CLOCK_REALTIME_COARSE => Some(Self::Realtime),
            CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_MONOTONIC_COARSE | CLOCK_BOOTTIME => {
                Some(Self::Monotonic)
            }
            _ => None,
        }
    }
}

impl Timespec {
    /// Размер структуры в памяти гостя.
    pub const BYTES: usize = size_of::<Self>();

    /// Время `duration`. Секунды сверх `i64::MAX` заменяются на `i64::MAX`.
    pub fn from_duration(duration: Duration) -> Self {
        Self {
            seconds: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
            nanoseconds: i64::from(duration.subsec_nanos()),
        }
    }

    /// Срок сна. Отрицательные секунды и наносекунды вне диапазона - `None`.
    pub fn to_duration(&self) -> Option<Duration> {
        let seconds = u64::try_from(self.seconds).ok()?;
        let nanoseconds = u32::try_from(self.nanoseconds)
            .ok()
            .filter(|nanoseconds| *nanoseconds < NANOSECONDS_PER_SECOND)?;

        Some(Duration::new(seconds, nanoseconds))
    }

    pub fn decode(bytes: &[u8; Self::BYTES]) -> Self {
        let (seconds, nanoseconds) = split_words(bytes);

        Self {
            seconds,
            nanoseconds,
        }
    }

    pub fn encode(&self) -> [u8; Self::BYTES] {
        join_words(self.seconds, self.nanoseconds)
    }
}

impl Timeval {
    /// Размер структуры в памяти гостя.
    pub const BYTES: usize = size_of::<Self>();

    /// Время `duration` с отброшенной долей микросекунды.
    pub fn from_duration(duration: Duration) -> Self {
        let Timespec {
            seconds,
            nanoseconds,
        } = Timespec::from_duration(duration);

        Self {
            seconds,
            microseconds: nanoseconds / i64::from(NANOSECONDS_PER_MICROSECOND),
        }
    }

    pub fn encode(&self) -> [u8; Self::BYTES] {
        join_words(self.seconds, self.microseconds)
    }
}

fn split_words(bytes: &[u8; 2 * WORD_BYTES]) -> (i64, i64) {
    let (first, second) = bytes.split_at(WORD_BYTES);
    let word = |half: &[u8]| half.try_into().map_or(0, i64::from_le_bytes);

    (word(first), word(second))
}

fn join_words(first: i64, second: i64) -> [u8; 2 * WORD_BYTES] {
    let mut bytes = [0; 2 * WORD_BYTES];
    let (head, tail) = bytes.split_at_mut(WORD_BYTES);
    head.copy_from_slice(&first.to_le_bytes());
    tail.copy_from_slice(&second.to_le_bytes());

    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_and_realtime_ids_are_known_and_others_are_not() {
        let clocks = [0, 1, 4, 5, 6, 7, 2, 99].map(Clock::from_id);

        assert_eq!(
            clocks,
            [
                Some(Clock::Realtime),
                Some(Clock::Monotonic),
                Some(Clock::Monotonic),
                Some(Clock::Realtime),
                Some(Clock::Monotonic),
                Some(Clock::Monotonic),
                None,
                None,
            ]
        );
    }

    #[test]
    fn sleep_deadline_rejects_negative_seconds_and_a_whole_second_of_nanoseconds() {
        let negative = Timespec {
            seconds: -1,
            nanoseconds: 0,
        };
        let overflowing = Timespec {
            seconds: 0,
            nanoseconds: 1_000_000_000,
        };
        let negative_nanoseconds = Timespec {
            seconds: 0,
            nanoseconds: -1,
        };

        assert_eq!(negative.to_duration(), None);
        assert_eq!(overflowing.to_duration(), None);
        assert_eq!(negative_nanoseconds.to_duration(), None);
    }

    #[test]
    fn duration_survives_a_round_trip_through_timespec_bytes() {
        let duration = Duration::new(1_760_000_000, 999_999_999);
        let bytes = Timespec::from_duration(duration).encode();

        assert_eq!(Timespec::decode(&bytes).to_duration(), Some(duration));
    }

    #[test]
    fn timeval_truncates_to_microseconds() {
        let timeval = Timeval::from_duration(Duration::new(3, 1_999));

        assert_eq!(
            timeval,
            Timeval {
                seconds: 3,
                microseconds: 1
            }
        );
        assert_eq!(timeval.encode()[WORD_BYTES..], 1_i64.to_le_bytes());
    }
}
