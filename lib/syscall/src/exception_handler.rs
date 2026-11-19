//! Регистрация обработчика исключений потока и адрес кадра исключения в памяти пользователя.

use crate::{USER_EXCEPTION_FRAME_SIZE, USER_VA_END};

const ENTRY_ALIGN: u64 = 4;
const FRAME_ALIGN: u64 = 16;
const FRAME_BYTES: u64 = USER_EXCEPTION_FRAME_SIZE as u64;

/// Обработчик исключений потока с ненулевым входом, выровненным по инструкции, ненулевой
/// вершиной стека, выровненной по стеку, и указателем локальных данных обработчика. Стек
/// занимает `stack_bytes` байт ниже вершины, его размер выровнен по стеку, больше кадра
/// исключения и не больше вершины.
///
/// Поток находится в обработке, пока его указатель стека лежит в этом стеке. Код обработчика держит
/// `sp` на своём стеке до возврата.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserExceptionHandler {
    entry: u64,
    stack_top: u64,
    stack_bytes: u64,
    tls: u64,
}

/// Адрес кадра [`crate::UserExceptionFrame`], кратный 16, при котором кадр целиком лежит
/// ниже [`USER_VA_END`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserFrameAddress(u64);

impl UserExceptionHandler {
    pub const fn new(entry: u64, stack_top: u64, stack_bytes: u64, tls: u64) -> Option<Self> {
        if entry == 0
            || !entry.is_multiple_of(ENTRY_ALIGN)
            || stack_top == 0
            || !stack_top.is_multiple_of(FRAME_ALIGN)
            || stack_bytes <= FRAME_BYTES
            || !stack_bytes.is_multiple_of(FRAME_ALIGN)
            || stack_bytes > stack_top
        {
            return None;
        }

        Some(Self {
            entry,
            stack_top,
            stack_bytes,
            tls,
        })
    }

    pub const fn entry(&self) -> u64 {
        self.entry
    }

    pub const fn stack_top(&self) -> u64 {
        self.stack_top
    }

    pub const fn stack_bytes(&self) -> u64 {
        self.stack_bytes
    }

    /// Поток с таким `sp` в коде пользователя находится в обработке. Вершина стека входит в
    /// диапазон, нижняя граница не входит.
    pub const fn stack_contains(&self, sp: u64) -> bool {
        sp > self.stack_top - self.stack_bytes && sp <= self.stack_top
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
    const STACK_BYTES: u64 = 0x1000;
    const SMALLEST_STACK: u64 = FRAME_BYTES + FRAME_ALIGN;
    const HIGHEST_ALIGNED: u64 = !0xF;

    #[test]
    fn handler_requires_aligned_nonzero_entry_and_stack_top() {
        assert!(UserExceptionHandler::new(ENTRY, STACK_TOP, STACK_BYTES, 0).is_some());
        assert_eq!(
            UserExceptionHandler::new(0, STACK_TOP, STACK_BYTES, 0),
            None
        );
        assert_eq!(
            UserExceptionHandler::new(ENTRY + 2, STACK_TOP, STACK_BYTES, 0),
            None
        );
        assert_eq!(UserExceptionHandler::new(ENTRY, 0, STACK_BYTES, 0), None);
        assert_eq!(
            UserExceptionHandler::new(ENTRY, STACK_TOP - 8, STACK_BYTES, 0),
            None
        );
    }

    #[test]
    fn handler_requires_an_aligned_stack_longer_than_the_frame_and_above_zero() {
        let handler =
            |stack_top, stack_bytes| UserExceptionHandler::new(ENTRY, stack_top, stack_bytes, 0);

        assert!(handler(STACK_TOP, SMALLEST_STACK).is_some());
        assert!(handler(STACK_TOP, STACK_TOP).is_some());
        assert_eq!(handler(STACK_TOP, 0), None);
        assert_eq!(handler(STACK_TOP, FRAME_BYTES), None);
        assert_eq!(handler(STACK_TOP, SMALLEST_STACK + 8), None);
        assert_eq!(handler(STACK_TOP, STACK_TOP + FRAME_ALIGN), None);
    }

    #[test]
    fn stack_holds_its_top_and_the_frame_address_but_not_its_lower_bound() {
        let handler = UserExceptionHandler::new(ENTRY, STACK_TOP, SMALLEST_STACK, 0).unwrap();
        let bottom = STACK_TOP - SMALLEST_STACK;

        assert!(handler.stack_contains(STACK_TOP));
        assert!(handler.stack_contains(STACK_TOP - FRAME_BYTES));
        assert!(handler.stack_contains(bottom + 1));
        assert!(!handler.stack_contains(bottom));
        assert!(!handler.stack_contains(STACK_TOP + 1));
        assert!(!handler.stack_contains(0));
        assert!(!handler.stack_contains(u64::MAX));
    }

    #[test]
    fn frame_lies_right_below_the_stack_top_inside_user_space() {
        let frame = |stack_top| {
            UserExceptionHandler::new(ENTRY, stack_top, SMALLEST_STACK, 0)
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
