//! Регистрация обработчика исключений потока и адрес кадра исключения в памяти пользователя.

use crate::{USER_EXCEPTION_FRAME_SIZE, USER_VA_END};

const ENTRY_ALIGN: u64 = 4;
const FRAME_ALIGN: u64 = 16;
const FRAME_BYTES: u64 = USER_EXCEPTION_FRAME_SIZE as u64;

/// Обработчик исключений потока с ненулевым входом, кратным 4, ненулевой вершиной стека,
/// кратной 16, и `TPIDR_EL0` обработчика.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserExceptionHandler {
    entry: u64,
    stack_top: u64,
    tls: u64,
}

/// Адрес кадра [`crate::UserExceptionFrame`], кратный 16, при котором кадр целиком лежит
/// ниже [`USER_VA_END`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserFrameAddress(u64);

impl UserExceptionHandler {
    pub const fn new(entry: u64, stack_top: u64, tls: u64) -> Option<Self> {
        if entry == 0
            || !entry.is_multiple_of(ENTRY_ALIGN)
            || stack_top == 0
            || !stack_top.is_multiple_of(FRAME_ALIGN)
        {
            return None;
        }

        Some(Self {
            entry,
            stack_top,
            tls,
        })
    }

    pub const fn entry(&self) -> u64 {
        self.entry
    }

    pub const fn stack_top(&self) -> u64 {
        self.stack_top
    }

    pub const fn tls(&self) -> u64 {
        self.tls
    }

    /// Адрес кадра вплотную под вершиной стека. `None`, если кадр не помещается между нулём
    /// и [`USER_VA_END`].
    pub const fn frame_address(&self) -> Option<UserFrameAddress> {
        match self.stack_top.checked_sub(FRAME_BYTES) {
            Some(va) => UserFrameAddress::new(va),
            None => None,
        }
    }
}

impl UserFrameAddress {
    pub const fn new(va: u64) -> Option<Self> {
        if !va.is_multiple_of(FRAME_ALIGN) {
            return None;
        }

        match va.checked_add(FRAME_BYTES) {
            Some(end) if end <= USER_VA_END => Some(Self(va)),
            _ => None,
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: u64 = 0x4000_1000;
    const STACK_TOP: u64 = 0x2000_2000;
    const HIGHEST_ALIGNED: u64 = !0xF;

    #[test]
    fn handler_requires_aligned_nonzero_entry_and_stack_top() {
        assert!(UserExceptionHandler::new(ENTRY, STACK_TOP, 0).is_some());
        assert_eq!(UserExceptionHandler::new(0, STACK_TOP, 0), None);
        assert_eq!(UserExceptionHandler::new(ENTRY + 2, STACK_TOP, 0), None);
        assert_eq!(UserExceptionHandler::new(ENTRY, 0, 0), None);
        assert_eq!(UserExceptionHandler::new(ENTRY, STACK_TOP - 8, 0), None);
    }

    #[test]
    fn frame_lies_right_below_the_stack_top_inside_user_space() {
        let frame = |stack_top| {
            UserExceptionHandler::new(ENTRY, stack_top, 0)
                .and_then(|handler| handler.frame_address())
                .map(UserFrameAddress::get)
        };
        assert_eq!(frame(STACK_TOP), Some(STACK_TOP - FRAME_BYTES));
        assert_eq!(frame(USER_VA_END), Some(USER_VA_END - FRAME_BYTES));
        assert_eq!(frame(USER_VA_END + 16), None);
        assert_eq!(frame(16), None);
    }

    #[test]
    fn frame_address_requires_alignment_and_room_below_user_va_end() {
        let last = USER_VA_END - FRAME_BYTES;

        assert_eq!(
            UserFrameAddress::new(last).map(UserFrameAddress::get),
            Some(last)
        );
        assert_eq!(UserFrameAddress::new(last + 16), None);
        assert_eq!(UserFrameAddress::new(0x1008), None);
        assert_eq!(UserFrameAddress::new(HIGHEST_ALIGNED), None);
    }
}
