#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(program) = linux_process::decode(data) else {
        return;
    };

    let _ = (
        program.placement(),
        program.span(),
        program.entry(),
        program.program_table(),
    );

    let input = data.as_ptr_range();
    for segment in program.segments() {
        // Байты сегмента заимствуются из входа, а пустой срез может указывать куда угодно.
        let bytes = segment.bytes.as_ptr_range();
        assert!(
            segment.bytes.is_empty() || (input.start <= bytes.start && bytes.end <= input.end),
            "segment bytes outside the input"
        );
    }
});
