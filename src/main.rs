use keeper_agent::{target_os, AGENT_NAME, VERSION};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--json") {
        println!(
            "{{\"agent\":\"{}\",\"version\":\"{}\",\"os\":\"{}\"}}",
            AGENT_NAME,
            VERSION,
            target_os()
        );
    } else {
        println!("{} v{} ({})", AGENT_NAME, VERSION, target_os());
    }
}
