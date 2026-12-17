// Responses are trees of small JSON values; mimalloc allocates and frees
// them faster than the platform allocators.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    std::process::exit(vigo_routing_kernel::standalone::main());
}
