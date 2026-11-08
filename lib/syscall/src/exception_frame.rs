//! Кадр исключения EL0, который ядро кладёт на стек обработчика исключений потока.
//!
//! Раскладка `#[repr(C)]` совпадает с сериализованной little-endian формой. Ядро пишет
//! и читает кадр байтами через [`UserExceptionFrame::to_bytes`] и
//! [`UserExceptionFrame::from_bytes`], а обработчик обращается к нему как к структуре.

/// Размер кадра в байтах. Кадр лежит на стеке по адресу, кратному 16.
pub const USER_EXCEPTION_FRAME_SIZE: usize = 832;

const WORD_BYTES: usize = 8;
const VECTOR_COUNT: usize = 32;
const SIMD_OFFSET: usize = 320;
const WORD_COUNT: usize = SIMD_OFFSET / WORD_BYTES;

const _: () = assert!(size_of::<UserExceptionFrame>() == USER_EXCEPTION_FRAME_SIZE);
const _: () = assert!(align_of::<UserExceptionFrame>() == 16);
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
    pub regs: [u64; 31],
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
            regs: [0; 31],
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

    pub fn to_bytes(&self) -> [u8; USER_EXCEPTION_FRAME_SIZE] {
        let words = self.regs.iter().copied().chain([
            self.sp,
            self.pc,
            self.pstate,
            self.tpidr_el0,
            self.fpcr,
            self.fpsr,
            self.esr,
            self.far,
            self.kind.0,
        ]);
        let vector_halves = self.simd.iter().flat_map(|vector| halves(*vector));

        let mut bytes = [0u8; USER_EXCEPTION_FRAME_SIZE];
        let (chunks, _) = bytes.as_chunks_mut::<WORD_BYTES>();
        for (chunk, word) in chunks.iter_mut().zip(words.chain(vector_halves)) {
            *chunk = word.to_le_bytes();
        }

        bytes
    }

    pub fn from_bytes(bytes: &[u8; USER_EXCEPTION_FRAME_SIZE]) -> Self {
        let (chunks, _) = bytes.as_chunks::<WORD_BYTES>();
        let mut values = chunks.iter().map(|chunk| u64::from_le_bytes(*chunk));

        let mut words = [0u64; WORD_COUNT];
        for (word, value) in words.iter_mut().zip(values.by_ref()) {
            *word = value;
        }
        let mut vector_halves = [0u64; VECTOR_COUNT * 2];
        for (half, value) in vector_halves.iter_mut().zip(values) {
            *half = value;
        }
        let mut simd = [0u128; VECTOR_COUNT];
        for (vector, [low, high]) in simd.iter_mut().zip(vector_halves.as_chunks::<2>().0) {
            *vector = u128::from(*low) | (u128::from(*high) << 64);
        }

        let [
            regs @ ..,
            sp,
            pc,
            pstate,
            tpidr_el0,
            fp_control,
            fp_status,
            esr,
            far,
            kind,
        ] = words;

        Self {
            regs,
            sp,
            pc,
            pstate,
            tpidr_el0,
            fpcr: fp_control,
            fpsr: fp_status,
            esr,
            far,
            kind: UserExceptionKind(kind),
            simd,
        }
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

#[allow(clippy::cast_possible_truncation)]
const fn halves(vector: u128) -> [u64; 2] {
    [vector as u64, (vector >> 64) as u64]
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

        assert_eq!(UserExceptionFrame::from_bytes(&frame.to_bytes()), frame);
    }

    #[test]
    fn zeroed_frame_is_all_zero_bytes() {
        assert_eq!(
            UserExceptionFrame::zeroed().to_bytes(),
            [0; USER_EXCEPTION_FRAME_SIZE]
        );
    }

    #[test]
    fn bytes_follow_the_struct_layout() {
        let mut frame = UserExceptionFrame::zeroed();
        frame.regs[1] = 0x11;
        frame.kind = UserExceptionKind(0x22);
        frame.simd[1] = (0x44 << 64) | 0x33;

        let bytes = frame.to_bytes();
        assert_eq!(bytes[8], 0x11);
        assert_eq!(bytes[312], 0x22);
        assert_eq!(bytes[SIMD_OFFSET + 16], 0x33);
        assert_eq!(bytes[SIMD_OFFSET + 24], 0x44);
    }
}
