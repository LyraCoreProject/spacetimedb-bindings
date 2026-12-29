use spacetimedb::native::abi;

#[unsafe(no_mangle)]
pub extern "C" fn lyracore_rules() -> *const abi::Header {
    static HEADER: abi::Header = abi::Header {
        version: abi::VERSION + 1,
        ..abi::HEADER
    };
    &HEADER
}
