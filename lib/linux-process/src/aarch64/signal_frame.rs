//! Кадр сигнала `rt_sigframe` Linux на AArch64.

use syscall::UserExceptionFrame;

use crate::{AltStack, InfoDetail, SignalInfo, SignalSet, abi::put};

/// Размер кадра `rt_sigframe` Linux на AArch64 в байтах.
pub const SIGNAL_FRAME_BYTES: usize = 4704;

/// Выравнивание указателя кадра сигнала на стеке гостя.
pub const SIGNAL_FRAME_ALIGN: u64 = 16;

/// Смещение `ucontext` от начала кадра `rt_sigframe`.
pub const SIGNAL_UCONTEXT_OFFSET: u64 = 128;

/// Смещение записи кадра вызова `(x29, x30)` от начала `rt_sigframe`.
pub const SIGNAL_FRAME_RECORD_OFFSET: u64 = 4688;

const SIGINFO_SI_ERRNO: usize = 4;
const SIGINFO_SI_CODE: usize = 8;
const SIGINFO_PAD_BEFORE_FIELD: usize = 12;
const SIGINFO_SI_FIELD: usize = 16;
const SIGINFO_BYTES: usize = 128;

const UC_HEADER: usize = 128;
const UC_STACK: usize = 144;
const UC_SIGMASK: usize = 168;
const UC_SIGMASK_TAIL: usize = UC_SIGMASK + SignalSet::BYTES;
const UC_MCONTEXT: usize = 304;
const MCONTEXT_REGS: usize = 312;
const MCONTEXT_SP: usize = 560;
const MCONTEXT_PC: usize = 568;
const MCONTEXT_PSTATE: usize = 576;
const MCONTEXT_PAD: usize = 584;
const MCONTEXT_RESERVED: usize = 592;
const MCONTEXT_RESERVED_BYTES: usize = 4096;
const FRAME_RECORD: usize = 4688;

const RECORD_HEADER_BYTES: usize = 8;
const RECORD_ALIGN: usize = 16;

const FPSIMD_MAGIC: u32 = 0x4650_8001;
const FPSIMD_BYTES: usize = 528;
const FPSIMD_BYTES_U32: u32 = 528;
const FPSIMD_VREGS_OFFSET: usize = 16;

const ESR_MAGIC: u32 = 0x4553_5201;
const ESR_BYTES: usize = 16;
const ESR_BYTES_U32: u32 = 16;

/// Состояние прерванного кода для записи в кадр сигнала.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    pub frame: &'a UserExceptionFrame,
    pub mask: SignalSet,
    pub stack: AltStack,
    pub esr: Option<u64>,
}

/// Маска и альтернативный стек, восстановленные из кадра сигнала.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoredContext {
    pub mask: SignalSet,
    pub stack: Option<AltStack>,
}

/// Отказ разбора кадра сигнала в `rt_sigreturn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Запись FPSIMD отсутствует либо область записей повреждена.
    Fpsimd,
}

/// Записывает кадр `rt_sigframe` в `memory`, зануляя только паддинг заголовков и завершающую
/// запись списка контекстов без перезаписи хвоста `__reserved`.
pub fn write_frame(
    memory: &mut [u8; SIGNAL_FRAME_BYTES],
    info: &SignalInfo,
    context: &Context<'_>,
) {
    put_u32(memory, 0, u32::from(info.signal.number()));
    put_u32(memory, SIGINFO_SI_ERRNO, 0);
    put_u32(memory, SIGINFO_SI_CODE, info.code.cast_unsigned());
    put_u32(memory, SIGINFO_PAD_BEFORE_FIELD, 0);
    let (fault_address, field_end) = match info.detail {
        InfoDetail::Sender { pid } => {
            put_u32(memory, SIGINFO_SI_FIELD, pid.cast_unsigned());
            (0, SIGINFO_SI_FIELD + 4)
        }
        InfoDetail::Address(address) => {
            put_u64(memory, SIGINFO_SI_FIELD, address);
            (address, SIGINFO_SI_FIELD + 8)
        }
    };
    zero_range(memory, field_end, SIGINFO_BYTES);

    // `uc_flags` и `uc_link` равны нулю; за записанным 8-байтным ядровым `uc_sigmask` зануляются
    // оставшиеся 120 байт пользовательского `sigset_t` и 8 байт выравнивания перед `uc_mcontext`.
    zero_range(memory, UC_HEADER, UC_STACK);
    let on_stack = context.stack.contains(context.frame.sp);
    put(memory, UC_STACK, &context.stack.encode(on_stack));
    put(memory, UC_SIGMASK, &context.mask.encode());
    zero_range(memory, UC_SIGMASK_TAIL, UC_MCONTEXT);
    put_u64(memory, UC_MCONTEXT, fault_address);

    for (index, &value) in context.frame.regs.iter().enumerate() {
        put_u64(memory, MCONTEXT_REGS + index * 8, value);
    }
    put_u64(memory, MCONTEXT_SP, context.frame.sp);
    put_u64(memory, MCONTEXT_PC, context.frame.pc);
    put_u64(memory, MCONTEXT_PSTATE, context.frame.pstate);
    put_u64(memory, MCONTEXT_PAD, 0);

    let mut cursor = MCONTEXT_RESERVED;
    write_fpsimd(memory, cursor, context.frame);
    cursor += FPSIMD_BYTES;
    if let Some(esr) = context.esr {
        put_u32(memory, cursor, ESR_MAGIC);
        put_u32(memory, cursor + 4, ESR_BYTES_U32);
        put_u64(memory, cursor + 8, esr);
        cursor += ESR_BYTES;
    }
    // Завершающая запись `_aarch64_ctx { magic: 0, size: 0 }` закрывает список контекстов.
    put_u64(memory, cursor, 0);

    put_u64(memory, FRAME_RECORD, context.frame.regs[29]);
    put_u64(memory, FRAME_RECORD + 8, context.frame.regs[30]);
}

/// Восстанавливает регистры, SIMD, маску и альтернативный стек из кадра `rt_sigframe`.
/// Некорректный `uc_stack` даёт `None`, оставляя альтернативный стек потока без изменений.
pub fn read_frame(
    memory: &[u8; SIGNAL_FRAME_BYTES],
    into: &mut UserExceptionFrame,
) -> Result<RestoredContext, FrameError> {
    let stack_bytes: &[u8; AltStack::BYTES] =
        slice_array(memory, UC_STACK).ok_or(FrameError::Fpsimd)?;
    let stack = AltStack::decode(stack_bytes).ok();

    let mask_bytes: &[u8; SignalSet::BYTES] =
        slice_array(memory, UC_SIGMASK).ok_or(FrameError::Fpsimd)?;
    let mask = SignalSet::decode(mask_bytes).blockable();

    let reserved = memory
        .get(MCONTEXT_RESERVED..MCONTEXT_RESERVED + MCONTEXT_RESERVED_BYTES)
        .ok_or(FrameError::Fpsimd)?;
    let (fp_status, fp_control, simd) = parse_fpsimd(reserved)?;
    load_mcontext_regs(memory, into)?;
    into.fpsr = u64::from(fp_status);
    into.fpcr = u64::from(fp_control);
    into.simd = simd;

    Ok(RestoredContext { mask, stack })
}

fn load_mcontext_regs(
    memory: &[u8; SIGNAL_FRAME_BYTES],
    into: &mut UserExceptionFrame,
) -> Result<(), FrameError> {
    let regs_bytes = memory
        .get(MCONTEXT_REGS..MCONTEXT_PSTATE + 8)
        .ok_or(FrameError::Fpsimd)?;
    let (words, _) = regs_bytes.as_chunks::<8>();
    let [regs @ .., sp, pc, pstate] = words else {
        return Err(FrameError::Fpsimd);
    };
    for (slot, chunk) in into.regs.iter_mut().zip(regs) {
        *slot = u64::from_le_bytes(*chunk);
    }
    into.sp = u64::from_le_bytes(*sp);
    into.pc = u64::from_le_bytes(*pc);
    into.pstate = u64::from_le_bytes(*pstate);

    Ok(())
}

#[allow(clippy::cast_possible_truncation)]
fn write_fpsimd(memory: &mut [u8; SIGNAL_FRAME_BYTES], offset: usize, frame: &UserExceptionFrame) {
    put_u32(memory, offset, FPSIMD_MAGIC);
    put_u32(memory, offset + 4, FPSIMD_BYTES_U32);
    put_u32(memory, offset + 8, frame.fpsr as u32);
    put_u32(memory, offset + 12, frame.fpcr as u32);
    for (index, &vector) in frame.simd.iter().enumerate() {
        put(
            memory,
            offset + FPSIMD_VREGS_OFFSET + index * 16,
            &vector.to_le_bytes(),
        );
    }
}

fn parse_fpsimd(reserved: &[u8]) -> Result<(u32, u32, [u128; 32]), FrameError> {
    let mut cursor = 0;
    let mut found = None;

    while let Some((magic, record)) = next_record(reserved, &mut cursor)? {
        if magic == FPSIMD_MAGIC {
            if record.len() != FPSIMD_BYTES || found.is_some() {
                return Err(FrameError::Fpsimd);
            }
            found = Some(read_fpsimd_record(record)?);
        } else if magic != ESR_MAGIC {
            return Err(FrameError::Fpsimd);
        }
    }

    found.ok_or(FrameError::Fpsimd)
}

fn next_record<'a>(
    reserved: &'a [u8],
    cursor: &mut usize,
) -> Result<Option<(u32, &'a [u8])>, FrameError> {
    let header = reserved
        .get(*cursor..*cursor + RECORD_HEADER_BYTES)
        .ok_or(FrameError::Fpsimd)?;
    let (words, _) = header.as_chunks::<4>();
    let &[magic_bytes, size_bytes] = words else {
        return Err(FrameError::Fpsimd);
    };
    let magic = u32::from_le_bytes(magic_bytes);
    let size = usize::try_from(u32::from_le_bytes(size_bytes)).map_err(|_| FrameError::Fpsimd)?;
    if magic == 0 && size == 0 {
        return Ok(None);
    }
    if !valid_record_header(magic, size) {
        return Err(FrameError::Fpsimd);
    }
    let end = cursor.checked_add(size).ok_or(FrameError::Fpsimd)?;
    let record = reserved.get(*cursor..end).ok_or(FrameError::Fpsimd)?;
    *cursor = end;

    Ok(Some((magic, record)))
}

const fn valid_record_header(magic: u32, size: usize) -> bool {
    magic != 0 && size != 0 && size.is_multiple_of(RECORD_ALIGN)
}

fn read_fpsimd_record(record: &[u8]) -> Result<(u32, u32, [u128; 32]), FrameError> {
    let fp_status = get_u32(record, 8).ok_or(FrameError::Fpsimd)?;
    let fp_control = get_u32(record, 12).ok_or(FrameError::Fpsimd)?;
    let vregs = record
        .get(FPSIMD_VREGS_OFFSET..FPSIMD_BYTES)
        .ok_or(FrameError::Fpsimd)?;
    let (chunks, _) = vregs.as_chunks::<16>();
    let mut simd = [0_u128; 32];
    for (slot, chunk) in simd.iter_mut().zip(chunks) {
        *slot = u128::from_le_bytes(*chunk);
    }

    Ok((fp_status, fp_control, simd))
}

fn slice_array<const N: usize>(bytes: &[u8], offset: usize) -> Option<&[u8; N]> {
    bytes.get(offset..offset + N)?.try_into().ok()
}

fn get_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    slice_array::<4>(bytes, offset)
        .copied()
        .map(u32::from_le_bytes)
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    put(bytes, offset, &value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    put(bytes, offset, &value.to_le_bytes());
}

fn zero_range(bytes: &mut [u8], start: usize, end: usize) {
    if let Some(slice) = bytes.get_mut(start..end) {
        slice.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MINSIGSTKSZ, SEGV_MAPERR, SI_TKILL, Signal};

    fn sample_frame() -> UserExceptionFrame {
        let mut frame = UserExceptionFrame::zeroed();
        for (index, reg) in frame.regs.iter_mut().enumerate() {
            *reg = 0x1000_0000 + index as u64;
        }
        frame.regs[29] = 0x7fff_0100;
        frame.regs[30] = 0x5500_0abc;
        frame.sp = 0x7000_1000;
        frame.pc = 0x5500_0120;
        frame.pstate = 0x6000_0000;
        frame.tpidr_el0 = 0x7000_8000;
        frame.fpcr = 0x0100_0000;
        frame.fpsr = 0x0000_0010;
        for (index, vector) in frame.simd.iter_mut().enumerate() {
            *vector = (u128::from(0xaa00 + index as u64) << 64) | (0xbb00 + index as u128);
        }
        frame
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn u64_at(bytes: &[u8], offset: usize) -> u64 {
        u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
    }

    #[test]
    fn frame_offsets_esr_and_round_trip_match_aarch64_linux_rt_sigframe() {
        let frame = sample_frame();
        let mut mask = SignalSet::EMPTY;
        mask.insert(Signal::from_number(10).unwrap());
        mask.insert(Signal::SIGKILL);
        let stack = AltStack {
            base: 0x7000_0000,
            size: MINSIGSTKSZ * 2,
            disabled: false,
        };
        let info = SignalInfo {
            signal: Signal::from_number(10).unwrap(),
            code: SI_TKILL,
            detail: InfoDetail::Sender { pid: 42 },
        };
        let mut bytes = [0xff_u8; SIGNAL_FRAME_BYTES];
        write_frame(
            &mut bytes,
            &info,
            &Context {
                frame: &frame,
                mask,
                stack,
                esr: None,
            },
        );

        assert_eq!(u32_at(&bytes, 0), 10);
        assert_eq!(u32_at(&bytes, 4), 0);
        assert_eq!(u32_at(&bytes, 8).cast_signed(), SI_TKILL);
        assert_eq!(u32_at(&bytes, 12), 0);
        assert_eq!(u32_at(&bytes, 16).cast_signed(), 42);
        assert_eq!(u32_at(&bytes, 20), 0);
        assert!(bytes[24..144].iter().all(|&byte| byte == 0));
        assert_eq!(u64_at(&bytes, 144), stack.base);
        assert_eq!(u32_at(&bytes, 152), 1);
        assert_eq!(u64_at(&bytes, 168), mask.bits());
        assert!(bytes[176..304].iter().all(|&byte| byte == 0));
        assert_eq!(u64_at(&bytes, 304), 0);
        assert_eq!(u64_at(&bytes, 312), frame.regs[0]);
        assert_eq!(u64_at(&bytes, 312 + 30 * 8), frame.regs[30]);
        assert_eq!(u64_at(&bytes, 560), frame.sp);
        assert_eq!(u64_at(&bytes, 568), frame.pc);
        assert_eq!(u64_at(&bytes, 576), frame.pstate);
        assert_eq!(u64_at(&bytes, 584), 0);
        assert_eq!(u32_at(&bytes, 592), FPSIMD_MAGIC);
        assert_eq!(u32_at(&bytes, 596), FPSIMD_BYTES_U32);
        assert_eq!(u64_at(&bytes, 592 + 528), 0);
        // Хвост `__reserved` за завершающей записью не перезаписывается.
        assert_eq!(bytes[592 + 536], 0xff);
        assert_eq!(u64_at(&bytes, 4688), frame.regs[29]);
        assert_eq!(u64_at(&bytes, 4696), frame.regs[30]);

        let mut restored = UserExceptionFrame::zeroed();
        restored.tpidr_el0 = frame.tpidr_el0;
        let context = read_frame(&bytes, &mut restored).unwrap();
        assert_eq!(restored.regs, frame.regs);
        assert_eq!(
            (restored.sp, restored.pc, restored.pstate),
            (frame.sp, frame.pc, frame.pstate)
        );
        assert_eq!((restored.fpcr, restored.fpsr), (frame.fpcr, frame.fpsr));
        assert_eq!(restored.simd, frame.simd);
        assert_eq!(restored.tpidr_el0, frame.tpidr_el0);
        assert_eq!(context.mask, mask.blockable());
        assert_eq!(context.stack, Some(stack));

        let fault_info = SignalInfo {
            signal: Signal::SIGSEGV,
            code: SEGV_MAPERR,
            detail: InfoDetail::Address(0x1234_5678),
        };
        write_frame(
            &mut bytes,
            &fault_info,
            &Context {
                frame: &frame,
                mask: SignalSet::EMPTY,
                stack: AltStack::DISABLED,
                esr: Some(0x9200_0004),
            },
        );
        assert_eq!(u64_at(&bytes, 16), 0x1234_5678);
        assert_eq!(u64_at(&bytes, 304), 0x1234_5678);
        assert_eq!(u32_at(&bytes, 592 + 528), ESR_MAGIC);
        assert_eq!(u32_at(&bytes, 592 + 532), ESR_BYTES_U32);
        assert_eq!(u64_at(&bytes, 592 + 536), 0x9200_0004);
        assert_eq!(u64_at(&bytes, 592 + 544), 0);
    }

    #[test]
    fn corrupted_fpsimd_or_record_headers_are_rejected() {
        let frame = sample_frame();
        let info = SignalInfo {
            signal: Signal::from_number(10).unwrap(),
            code: SI_TKILL,
            detail: InfoDetail::Sender { pid: 1 },
        };
        let fresh = || {
            let mut bytes = [0xff_u8; SIGNAL_FRAME_BYTES];
            write_frame(
                &mut bytes,
                &info,
                &Context {
                    frame: &frame,
                    mask: SignalSet::EMPTY,
                    stack: AltStack::DISABLED,
                    esr: None,
                },
            );
            bytes
        };
        let mut target = UserExceptionFrame::zeroed();

        let mut zeroed = fresh();
        zeroed[592..600].fill(0);
        assert_eq!(read_frame(&zeroed, &mut target), Err(FrameError::Fpsimd));

        for (magic, size) in [
            (0x9999_0001_u32, 16_u32),
            (FPSIMD_MAGIC, 16),
            (FPSIMD_MAGIC, 20),
        ] {
            let mut bad = fresh();
            bad[592..596].copy_from_slice(&magic.to_le_bytes());
            bad[596..600].copy_from_slice(&size.to_le_bytes());
            assert_eq!(read_frame(&bad, &mut target), Err(FrameError::Fpsimd));
        }

        for (magic, size) in [(ESR_MAGIC, 0_u32), (0, 16)] {
            let mut bad = fresh();
            bad[592 + FPSIMD_BYTES..592 + FPSIMD_BYTES + 4].copy_from_slice(&magic.to_le_bytes());
            bad[592 + FPSIMD_BYTES + 4..592 + FPSIMD_BYTES + 8]
                .copy_from_slice(&size.to_le_bytes());
            assert_eq!(read_frame(&bad, &mut target), Err(FrameError::Fpsimd));
        }

        let mut duplicate = fresh();
        duplicate.copy_within(592..592 + FPSIMD_BYTES, 592 + FPSIMD_BYTES);
        put_u64(&mut duplicate, 592 + 2 * FPSIMD_BYTES, 0);
        assert_eq!(read_frame(&duplicate, &mut target), Err(FrameError::Fpsimd));
    }
}
