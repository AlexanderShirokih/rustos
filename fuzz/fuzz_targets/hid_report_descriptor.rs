#![no_main]

use hid::ReportDescriptor;
use libfuzzer_sys::fuzz_target;

// Первый байт входа задаёт длину хвоста, который служит отчётом для чтения полей.
fuzz_target!(|data: &[u8]| {
    let Some((&report_len, rest)) = data.split_first() else {
        return;
    };
    let (descriptor, report) = rest.split_at(rest.len().saturating_sub(usize::from(report_len)));
    let Ok(descriptor) = ReportDescriptor::parse(descriptor) else {
        return;
    };

    for field in descriptor.fields() {
        let _ = descriptor.report_bytes(field.kind, field.report);
        for index in 0..field.count {
            let _ = field.usage(index);
            if let Some(value) = field.value(report, index) {
                let _ = field.usage_of(value);
            }
        }
        let _ = field
            .changes(report, report.get(1..).unwrap_or_default())
            .count();
    }
});
