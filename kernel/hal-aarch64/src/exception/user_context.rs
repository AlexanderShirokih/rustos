//! Реализация [`syscall_kernel::UserExceptionContext`] для aarch64-фрейма исключения.
//!
//! Кадр [`UserExceptionFrame`] переносит регистры EL0 из фрейма и обратно. `pstate` кадра
//! хранит `SPSR_EL1`, `pc` - `ELR_EL1`, `sp` - `SP_EL0`. Поток возобновляется только в EL0t
//! AArch64 без маски прерываний, и из `pstate` кадра принимаются флаги условий NZCV.

use syscall::{UserExceptionFrame, UserExceptionHandler};
use syscall_kernel::{UserExceptionContext, WrittenFrame};

use super::{exceptions::ExceptionFrame, gpreg::GpReg, spsr::Spsr};

impl UserExceptionContext for ExceptionFrame {
    fn save_user_state(&self) -> UserExceptionFrame {
        UserExceptionFrame {
            regs: self.regs.map(u64::from),
            sp: self.sp_el0,
            pc: self.elr,
            pstate: self.spsr.raw(),
            tpidr_el0: self.tpidr_el0,
            fpcr: self.fpcr,
            fpsr: self.fpsr,
            esr: self.esr.raw(),
            far: if self.esr.fault_address_valid() {
                self.far
            } else {
                0
            },
            simd: self.simd_regs,
            ..UserExceptionFrame::zeroed()
        }
    }

    fn load_user_state(&mut self, frame: &UserExceptionFrame) {
        self.regs = frame.regs.map(GpReg::from_u64);
        self.sp_el0 = frame.sp;
        self.elr = frame.pc;
        self.spsr = Spsr::el0t_with_flags(frame.pstate);
        self.tpidr_el0 = frame.tpidr_el0;
        self.fpcr = frame.fpcr;
        self.fpsr = frame.fpsr;
        self.simd_regs = frame.simd;
    }

    fn enter_handler(&mut self, handler: &UserExceptionHandler, frame: &WrittenFrame) {
        self.elr = handler.entry();
        self.regs[0] = GpReg::from_u64(frame.address());
        self.sp_el0 = frame.address();
        self.tpidr_el0 = handler.tls();
        self.spsr = Spsr::EL0T;
    }
}
