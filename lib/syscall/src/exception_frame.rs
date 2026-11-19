//! Кадр исключения EL0, который ядро кладёт на стек обработчика исключений потока.
//!
//! Раскладка `#[repr(C)]` совпадает с сериализованной little-endian формой. Ядро пишет
//! и читает кадр байтами через [`UserExceptionFrame::as_bytes`] и
//! [`UserExceptionFrame::as_bytes_mut`], а обработчик обращается к нему как к структуре.

/// Размер кадра в байтах. Кадр лежит на стеке по адресу, кратному 16.
pub const USER_EXCEPTION_FRAME_SIZE: usize = 832;

const REG_COUNT: usize = 31;
const VECTOR_COUNT: usize = 32;
const SIMD_OFFSET: usize = 320;

const _: () = assert!(cfg!(target_endian = "little"));
const _: () = assert!(size_of::<UserExceptionFrame>() == USER_EXCEPTION_FRAME_SIZE);
const _: () = assert!(align_of::<UserExceptionFrame>() == 16);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, regs) == 0);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, sp) == 248);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, pc) == 256);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, pstate) == 264);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, tpidr_el0) == 272);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, fpcr) == 280);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, fpsr) == 288);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, esr) == 296);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, far) == 304);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, kind) == 312);
const _: () = assert!(core::mem::offset_of!(UserExceptionFrame, simd) == SIMD_OFFSET);

/// Регистровое состояние EL0 потока на момент исключения и описание исключения.
///
/// `ThreadExceptionReturn` загружает из кадра регистры, `sp`, `pc`, `tpidr_el0`, `fpcr`,
/// `fpsr`, `simd` и флаги условий NZCV из `pstate`. Поля `esr`, `far`, `kind` и остальные
/// биты `pstate` ядро при возврате не читает.
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserExceptionFrame {
    /// Регистры общего назначения `x0`-`x30`.
    pub regs: [u64; REG_COUNT],
    /// Указатель стека EL0.
    pub sp: u64,
    /// Адрес инструкции, с которой поток продолжит работу.
    pub pc: u64,
    /// `PSTATE` потока в формате `SPSR_EL1`.
    pub pstate: u64,
    /// Указатель локальных данных потока.
    pub tpidr_el0: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    /// Синдром исключения в формате `ESR_EL1`.
    pub esr: u64,
    /// Адрес ошибки в формате `FAR_EL1` у исключения, синдром которого его сообщает, иначе 0.
    pub far: u64,
    pub kind: UserExceptionKind,
    /// Регистры SIMD/FP `v0`-`v31` целиком.
    pub simd: [u128; VECTOR_COUNT],
}

/// Вид события кадра.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserExceptionKind(u64);

impl UserExceptionFrame {
    pub const fn zeroed() -> Self {
        Self {
            regs: [0; REG_COUNT],
            sp: 0,
            pc: 0,
            pstate: 0,
            tpidr_el0: 0,
            fpcr: 0,
            fpsr: 0,
            esr: 0,
            far: 0,
            kind: UserExceptionKind::SYNCHRONOUS,
            simd: [0; VECTOR_COUNT],
        }
    }

    /// Байтовое представление кадра в little-endian без копирования.
    #[allow(unsafe_code)]
    pub fn as_bytes(&self) -> &[u8; USER_EXCEPTION_FRAME_SIZE] {
        // SAFETY: смещения и размер выше подтверждают отсутствие padding. Все поля
        // инициализированы, платформа little-endian, ссылка заимствует память `self`.
        unsafe { &*core::ptr::from_ref(self).cast::<[u8; USER_EXCEPTION_FRAME_SIZE]>() }
    }

    /// Изменяемое байтовое представление кадра. Любой набор байтов допустим.
    #[allow(unsafe_code)]
    pub fn as_bytes_mut(&mut self) -> &mut [u8; USER_EXCEPTION_FRAME_SIZE] {
        // SAFETY: кадр без padding состоит из u64, u128 и прозрачного UserExceptionKind(u64).
        // Любой набор бит допустим для этих типов; ссылка заимствует `self` эксклюзивно.
        unsafe { &mut *core::ptr::from_mut(self).cast::<[u8; USER_EXCEPTION_FRAME_SIZE]>() }
    }
}

impl UserExceptionKind {
    /// Синхронное исключение потока.
    pub const SYNCHRONOUS: Self = Self(0);
    /// Запрос прерывания потока (`ThreadInterrupt`). `esr` и `far` кадра равны нулю, `pc` -
    /// адресу инструкции, на которой запрос застал поток.
    pub const INTERRUPT: Self = Self(1);

    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_round_trip_keeps_every_field() {
        let mut frame = UserExceptionFrame::zeroed();
        for (index, reg) in frame.regs.iter_mut().enumerate() {
            *reg = 0x1000 + index as u64;
        }
        frame.sp = 0x2000;
        frame.pc = 0x3000;
        frame.pstate = 0x4000_0000;
        frame.tpidr_el0 = 0x5000;
        frame.fpcr = 0x6000;
        frame.fpsr = 0x7000;
        frame.esr = 0x5600_0000;
        frame.far = 0x8000;
        frame.kind = UserExceptionKind(9);
        for (index, vector) in frame.simd.iter_mut().enumerate() {
            *vector = (u128::from(!(index as u64)) << 64) | index as u128;
        }

        let mut restored = UserExceptionFrame::zeroed();
        restored.as_bytes_mut().copy_from_slice(frame.as_bytes());

        assert_eq!(restored, frame);
    }

    #[test]
    fn zeroed_frame_is_all_zero_bytes() {
        assert_eq!(
            UserExceptionFrame::zeroed().as_bytes(),
            &[0; USER_EXCEPTION_FRAME_SIZE]
        );
    }

    #[test]
    fn bytes_follow_the_struct_layout() {
        let mut frame = UserExceptionFrame::zeroed();
        frame.regs[1] = 0x11;
        frame.kind = UserExceptionKind(0x22);
        frame.simd[1] = (0x44 << 64) | 0x33;

        let bytes = frame.as_bytes();
        assert_eq!(bytes[8], 0x11);
        assert_eq!(bytes[312], 0x22);
        assert_eq!(bytes[SIMD_OFFSET + 16], 0x33);
        assert_eq!(bytes[SIMD_OFFSET + 24], 0x44);
    }

    #[test]
    fn a_mutable_byte_view_accepts_every_bit_pattern_in_little_endian_order() {
        let mut frame = UserExceptionFrame::zeroed();
        let mut bytes = [0u8; USER_EXCEPTION_FRAME_SIZE];
        for (byte, value) in bytes.iter_mut().zip((0..=u8::MAX).cycle()) {
            *byte = value;
        }
        frame.as_bytes_mut().copy_from_slice(&bytes);

        let words = bytes.as_chunks::<8>().0;
        let expected_words = words.iter().take(40).map(|word| u64::from_le_bytes(*word));
        let scalars = [
            frame.sp,
            frame.pc,
            frame.pstate,
            frame.tpidr_el0,
            frame.fpcr,
            frame.fpsr,
            frame.esr,
            frame.far,
            frame.kind.raw(),
        ];
        assert!(
            frame
                .regs
                .iter()
                .chain(&scalars)
                .copied()
                .eq(expected_words)
        );
        for (vector, bytes) in frame
            .simd
            .iter()
            .zip(bytes[SIMD_OFFSET..].as_chunks::<16>().0)
        {
            assert_eq!(*vector, u128::from_le_bytes(*bytes));
        }
        frame.as_bytes_mut().fill(0xff);
        assert_eq!(frame.kind.raw(), u64::MAX);
        assert_eq!(frame.simd, [u128::MAX; VECTOR_COUNT]);
    }
}
