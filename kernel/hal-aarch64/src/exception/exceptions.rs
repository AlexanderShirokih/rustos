use core::{
    arch::{asm, global_asm, naked_asm},
    fmt::Write,
};

use kbase::StaticString;
use syscall_kernel::USER_EXCEPTION_EXIT_CODE;

use super::{
    esr::{Esr, ExceptionClass},
    gpreg::GpReg,
    spsr::Spsr,
};
use crate::write_sysreg;

const EXCEPTION_BUF_SIZE: usize = 2048;

const _: () = assert!(
    size_of::<ExceptionFrame>().is_multiple_of(16),
    "AArch64 ABI keeps the stack 16-byte aligned, so the frame size must be a multiple of 16"
);
const _: () = assert!(
    core::mem::offset_of!(ExceptionFrame, sp_el0) == 288,
    "exception_entry! reaches sp_el0 by a literal offset"
);
const _: () = assert!(
    core::mem::offset_of!(ExceptionFrame, tpidr_el0) == 296,
    "exception_entry! reaches tpidr_el0 by a literal offset"
);
const _: () = assert!(
    core::mem::offset_of!(ExceptionFrame, simd_regs) == 304,
    "exception_entry! reaches simd_regs by a literal offset"
);
const _: () = assert!(
    core::mem::offset_of!(ExceptionFrame, fpcr) == 816,
    "exception_entry! reaches fpcr by a literal offset"
);
const _: () = assert!(
    core::mem::offset_of!(ExceptionFrame, fpsr) == 824,
    "exception_entry! reaches fpsr by a literal offset"
);

#[repr(C)]
pub(crate) struct ExceptionFrame {
    /// Регистры общего назначения x0-x30.
    pub regs: [GpReg; 31],
    /// Указатель стека на момент исключения (до выделения фрейма).
    pub sp: u64,
    /// Exception Link Register - адрес возврата.
    pub elr: u64,
    /// Saved Program Status Register.
    pub spsr: Spsr,
    /// Exception Syndrome Register - описание причины исключения.
    pub esr: Esr,
    /// Fault Address Register - адрес, вызвавший исключение (для aborts).
    pub far: u64,
    /// Пользовательский указатель стека (SP_EL0). Аппаратура не меняет регистр при входе в
    /// исключение. Кадр сохраняет значение на входе и восстанавливает его перед `eret`. Запись
    /// в это поле между входом и выходом становится новым SP_EL0 после возврата.
    pub sp_el0: u64,
    /// Указатель локальных данных потока (TPIDR_EL0) сохраняется на входе и восстанавливается
    /// перед `eret`.
    pub tpidr_el0: u64,
    /// Регистры SIMD/FP v0-v31 целиком.
    pub simd_regs: [u128; 32],
    /// Floating-point Control Register.
    pub fpcr: u64,
    /// Floating-point Status Register.
    pub fpsr: u64,
}

#[repr(u64)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum ExceptionKind {
    Sync = 0,
    Irq = 1,
    Fiq = 2,
    SError = 3,
}

// Таблица векторов исключений. Явная .text: без неё блок наследует секцию
// предыдущего global_asm и вектора могут уехать из .text. Директива .text
// (а не .section .text) совместима и с ELF, и с Mach-O host-ассемблером.
global_asm!(
    ".text",
    ".balign 2048",
    ".global exception_vectors",
    "exception_vectors:",

    // Группа 0: Current EL with SP_EL0
    ".balign 128",
    "b {sync_current_el_sp0}",
    ".balign 128",
    "b {irq_current_el_sp0}",
    ".balign 128",
    "b {fiq_current_el_sp0}",
    ".balign 128",
    "b {serror_current_el_sp0}",

    // Группа 1: Current EL with SP_ELx
    ".balign 128",
    "b {sync_current_el_spx}",
    ".balign 128",
    "b {irq_current_el_spx}",
    ".balign 128",
    "b {fiq_current_el_spx}",
    ".balign 128",
    "b {serror_current_el_spx}",

    // Группа 2: Lower EL using AArch64
    ".balign 128",
    "b {sync_lower_el_a64}",
    ".balign 128",
    "b {irq_lower_el_a64}",
    ".balign 128",
    "b {fiq_lower_el_a64}",
    ".balign 128",
    "b {serror_lower_el_a64}",

    // Группа 3: Lower EL using AArch32
    ".balign 128",
    "b {sync_lower_el_a32}",
    ".balign 128",
    "b {irq_lower_el_a32}",
    ".balign 128",
    "b {fiq_lower_el_a32}",
    ".balign 128",
    "b {serror_lower_el_a32}",

    sync_current_el_sp0   = sym sync_current_el_sp0,
    irq_current_el_sp0    = sym irq_current_el_sp0,
    fiq_current_el_sp0    = sym fiq_current_el_sp0,
    serror_current_el_sp0 = sym serror_current_el_sp0,

    sync_current_el_spx   = sym sync_current_el_spx,
    irq_current_el_spx    = sym irq_current_el_spx,
    fiq_current_el_spx    = sym fiq_current_el_spx,
    serror_current_el_spx = sym serror_current_el_spx,

    sync_lower_el_a64     = sym sync_lower_el_a64,
    irq_lower_el_a64      = sym irq_lower_el_a64,
    fiq_lower_el_a64      = sym fiq_lower_el_a64,
    serror_lower_el_a64   = sym serror_lower_el_a64,

    sync_lower_el_a32     = sym sync_lower_el_a32,
    irq_lower_el_a32      = sym irq_lower_el_a32,
    fiq_lower_el_a32      = sym fiq_lower_el_a32,
    serror_lower_el_a32   = sym serror_lower_el_a32,
);

pub(crate) struct ExceptionVectors {
    _table: [u8; 2048],
}

impl ExceptionVectors {
    pub(crate) fn instance() -> &'static Self {
        #[allow(improper_ctypes)]
        unsafe extern "C" {
            static exception_vectors: ExceptionVectors;
        }
        // SAFETY: `exception_vectors` определён global_asm-блоком выше в этом модуле и линкер
        // размещает его в .text вместе с ядром; символ существует в течение всей жизни ядра,
        // так что ссылка `&'static` корректна.
        unsafe { &exception_vectors }
    }

    pub(crate) fn install(&self) {
        // SAFETY: Прерывания замаскированы (DAIF). Адрес таблицы векторов
        // выровнен на 2KB (требование ARMv8) - обеспечивается `.balign 2048` в global_asm-блоке.
        unsafe {
            write_sysreg!(vbar_el1, core::ptr::from_ref::<Self>(self) as usize);
            asm!("isb", options(nomem, nostack, preserves_flags));
        }
    }
}

extern "C" fn exception_handler(frame: &mut ExceptionFrame, kind: ExceptionKind) {
    match kind {
        ExceptionKind::Sync => sync_handler(frame),
        ExceptionKind::Irq => irq_handler(frame),
        ExceptionKind::Fiq => fiq_handler(frame),
        ExceptionKind::SError => serror_handler(frame),
    }
}

extern "C" fn exception_exit(frame: &ExceptionFrame) {
    // Граница возврата в EL0. Кадры обработчика уже размотаны, IRQ подтверждено, и поток с
    // запросом выхода завершается здесь, не вернувшись в код пользователя.
    if frame.spsr.originates_from_el0() {
        capability::exit_if_requested();
    }
}

// SAFETY: `sp` указывает на `ExceptionFrame`, который положил вектор исключения либо
// `el0_entry_shim`, а IRQ замаскированы до `eret`.
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn exception_return() -> ! {
    naked_asm!(
        "mov x0, sp",
        "bl  {exit}",

        // Системные регистры (до восстановления GPR, т.к. x9/x10 - временные)
        "ldp x9,  x10, [sp, #256]",
        "msr elr_el1,  x9",
        "msr spsr_el1, x10",
        "ldp x9,  x10, [sp, #288]",
        "msr sp_el0,  x9",
        "msr tpidr_el0, x10",

        // SIMD/FP: запись FPCR синхронизирует сам `eret` как context synchronization
        // event, отдельный `isb` не нужен.
        "ldr x9,  [sp, #816]",
        "msr fpcr, x9",
        "ldr x9,  [sp, #824]",
        "msr fpsr, x9",
        "ldp q0,  q1,  [sp, #304]",
        "ldp q2,  q3,  [sp, #336]",
        "ldp q4,  q5,  [sp, #368]",
        "ldp q6,  q7,  [sp, #400]",
        "ldp q8,  q9,  [sp, #432]",
        "ldp q10, q11, [sp, #464]",
        "ldp q12, q13, [sp, #496]",
        "ldp q14, q15, [sp, #528]",
        "ldp q16, q17, [sp, #560]",
        "ldp q18, q19, [sp, #592]",
        "ldp q20, q21, [sp, #624]",
        "ldp q22, q23, [sp, #656]",
        "ldp q24, q25, [sp, #688]",
        "ldp q26, q27, [sp, #720]",
        "ldp q28, q29, [sp, #752]",
        "ldp q30, q31, [sp, #784]",

        // Регистры общего назначения
        "ldp x0,  x1,  [sp, #0]",
        "ldp x2,  x3,  [sp, #16]",
        "ldp x4,  x5,  [sp, #32]",
        "ldp x6,  x7,  [sp, #48]",
        "ldp x8,  x9,  [sp, #64]",
        "ldp x10, x11, [sp, #80]",
        "ldp x12, x13, [sp, #96]",
        "ldp x14, x15, [sp, #112]",
        "ldp x16, x17, [sp, #128]",
        "ldp x18, x19, [sp, #144]",
        "ldp x20, x21, [sp, #160]",
        "ldp x22, x23, [sp, #176]",
        "ldp x24, x25, [sp, #192]",
        "ldp x26, x27, [sp, #208]",
        "ldp x28, x29, [sp, #224]",
        "ldr x30, [sp, #240]",

        "add sp, sp, #{frame_size}",
        "eret",
        frame_size = const core::mem::size_of::<ExceptionFrame>(),
        exit = sym exception_exit,
    )
}

fn sync_handler(frame: &mut ExceptionFrame) {
    if frame.esr.exception_class() == ExceptionClass::Svc {
        syscall_kernel::dispatch(frame);
        return;
    }

    if frame.spsr.originates_from_el0() {
        if syscall_kernel::deliver_user_exception(frame).is_ok() {
            return;
        }
        let process_name = capability::current_process_name();
        klog::error!(
            "EL0 exception in '{}': {}, ESR={:#010x} ELR={:#018x} FAR={:#018x} SP_EL0={:#018x} LR={:#018x}",
            process_name.as_ref().map_or("?", |name| name.as_str()),
            frame.esr.exception_class().description(),
            frame.esr.raw(),
            frame.elr,
            frame.far,
            frame.sp_el0,
            frame.regs[30],
        );
        capability::process_exit(USER_EXCEPTION_EXIT_CODE);
    }

    let ec = frame.esr.exception_class();
    let iss = frame.esr.iss();

    let mut buf = StaticString::<EXCEPTION_BUF_SIZE>::new();
    let _ = writeln!(buf, "Synchronous exception");
    let _ = writeln!(
        buf,
        "  EC:   {:#04x} ({})",
        frame.esr.raw() >> 26,
        ec.description()
    );
    let _ = writeln!(buf, "  ISS:  {iss:#010x}");
    write_frame(&mut buf, frame);

    panic!("{}", buf);
}

fn irq_handler(_frame: &ExceptionFrame) {
    kernelspace::irq_bridge::dispatch_interrupt();
}

fn fiq_handler(frame: &ExceptionFrame) {
    let mut buf = StaticString::<EXCEPTION_BUF_SIZE>::new();
    let _ = writeln!(buf, "FIQ");
    write_frame(&mut buf, frame);

    panic!("{}", buf);
}

fn serror_handler(frame: &ExceptionFrame) {
    let iss = frame.esr.iss();

    let mut buf = StaticString::<EXCEPTION_BUF_SIZE>::new();
    let _ = writeln!(buf, "SError (asynchronous hardware error)");
    let _ = writeln!(buf, "  ISS:  {iss:#010x}");
    write_frame(&mut buf, frame);

    panic!("{}", buf);
}

fn write_frame(buf: &mut StaticString<EXCEPTION_BUF_SIZE>, frame: &ExceptionFrame) {
    let _ = writeln!(buf, "  ELR:  {:#018x}", frame.elr);
    let _ = writeln!(buf, "  FAR:  {:#018x}", frame.far);
    let _ = writeln!(buf, "  ESR:  {:#018x}", frame.esr.raw());
    let _ = writeln!(buf, "  SPSR: {:#018x}", frame.spsr);
    let _ = writeln!(buf, "  SP:   {:#018x}", frame.sp);
    let _ = writeln!(buf, "  SP_EL0: {:#018x}", frame.sp_el0);
    let _ = writeln!(buf, "  TPIDR_EL0: {:#018x}", frame.tpidr_el0);
    let _ = writeln!(buf, "Registers:");

    let r = &frame.regs;
    (0..7).for_each(|group| {
        let i = group * 4;
        let _ = writeln!(
            buf,
            "  x{:02}={:#018x} x{:02}={:#018x} x{:02}={:#018x} x{:02}={:#018x}",
            i,
            r[i],
            i + 1,
            r[i + 1],
            i + 2,
            r[i + 2],
            i + 3,
            r[i + 3]
        );
    });
    let _ = writeln!(
        buf,
        "  x28={:#018x} x29={:#018x} x30={:#018x}",
        r[28], r[29], r[30]
    );
}

macro_rules! exception_entry {
    ($name:ident, $kind:expr) => {
        #[unsafe(naked)]
        extern "C" fn $name() {
            naked_asm!(
                // Сохранение контекста
                "sub sp, sp, #{frame_size}",

                // Регистры общего назначения x0-x29 (15 пар)
                "stp x0,  x1,  [sp, #0]",
                "stp x2,  x3,  [sp, #16]",
                "stp x4,  x5,  [sp, #32]",
                "stp x6,  x7,  [sp, #48]",
                "stp x8,  x9,  [sp, #64]",
                "stp x10, x11, [sp, #80]",
                "stp x12, x13, [sp, #96]",
                "stp x14, x15, [sp, #112]",
                "stp x16, x17, [sp, #128]",
                "stp x18, x19, [sp, #144]",
                "stp x20, x21, [sp, #160]",
                "stp x22, x23, [sp, #176]",
                "stp x24, x25, [sp, #192]",
                "stp x26, x27, [sp, #208]",
                "stp x28, x29, [sp, #224]",

                // x30 (LR) и оригинальный SP (до sub)
                "add x9, sp, #{frame_size}",
                "stp x30, x9, [sp, #240]",

                // Системные регистры: ELR, SPSR, ESR, FAR, SP_EL0
                "mrs x9,  elr_el1",
                "mrs x10, spsr_el1",
                "stp x9,  x10, [sp, #256]",
                "mrs x9,  esr_el1",
                "mrs x10, far_el1",
                "stp x9,  x10, [sp, #272]",
                "mrs x9,  sp_el0",
                "mrs x10, tpidr_el0",
                "stp x9,  x10, [sp, #288]",

                // Кадр несёт весь регистровый файл SIMD/FP: код ядра между трапом и
                // возвратом эмитит NEON.
                "stp q0,  q1,  [sp, #304]",
                "stp q2,  q3,  [sp, #336]",
                "stp q4,  q5,  [sp, #368]",
                "stp q6,  q7,  [sp, #400]",
                "stp q8,  q9,  [sp, #432]",
                "stp q10, q11, [sp, #464]",
                "stp q12, q13, [sp, #496]",
                "stp q14, q15, [sp, #528]",
                "stp q16, q17, [sp, #560]",
                "stp q18, q19, [sp, #592]",
                "stp q20, q21, [sp, #624]",
                "stp q22, q23, [sp, #656]",
                "stp q24, q25, [sp, #688]",
                "stp q26, q27, [sp, #720]",
                "stp q28, q29, [sp, #752]",
                "stp q30, q31, [sp, #784]",
                "mrs x9,  fpcr",
                "str x9,  [sp, #816]",
                "mrs x9,  fpsr",
                "str x9,  [sp, #824]",

                // Вызов Rust-диспетчера
                // x0 = &mut ExceptionFrame, x1 = ExceptionKind (u64)
                "mov x0, sp",
                "mov x1, #{kind}",
                "bl  {handler}",

                "b   {exception_return}",

                frame_size = const core::mem::size_of::<ExceptionFrame>(),
                kind       = const ($kind),
                handler    = sym exception_handler,
                exception_return = sym exception_return,
            );
        }
    };
}

// Current EL with SP_EL0
exception_entry!(sync_current_el_sp0, ExceptionKind::Sync as u64);
exception_entry!(irq_current_el_sp0, ExceptionKind::Irq as u64);
exception_entry!(fiq_current_el_sp0, ExceptionKind::Fiq as u64);
exception_entry!(serror_current_el_sp0, ExceptionKind::SError as u64);

// Current EL with SP_ELx
exception_entry!(sync_current_el_spx, ExceptionKind::Sync as u64);
exception_entry!(irq_current_el_spx, ExceptionKind::Irq as u64);
exception_entry!(fiq_current_el_spx, ExceptionKind::Fiq as u64);
exception_entry!(serror_current_el_spx, ExceptionKind::SError as u64);

// Lower EL using AArch64
exception_entry!(sync_lower_el_a64, ExceptionKind::Sync as u64);
exception_entry!(irq_lower_el_a64, ExceptionKind::Irq as u64);
exception_entry!(fiq_lower_el_a64, ExceptionKind::Fiq as u64);
exception_entry!(serror_lower_el_a64, ExceptionKind::SError as u64);

// Lower EL using AArch32
exception_entry!(sync_lower_el_a32, ExceptionKind::Sync as u64);
exception_entry!(irq_lower_el_a32, ExceptionKind::Irq as u64);
exception_entry!(fiq_lower_el_a32, ExceptionKind::Fiq as u64);
exception_entry!(serror_lower_el_a32, ExceptionKind::SError as u64);
