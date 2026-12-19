//! Prints each built-in profile's name, role and op hash, tab-separated.
//!
//! For `scripts/load/seed.sql`, which writes derivative rows directly and has to name the profile by the hash
//! the delivery path resolves it through. Asking the code for the hash, rather than pinning it in the script,
//! is what keeps a renderer revision bump from silently seeding thumbnails nothing will serve.

fn main() {
    for profile in dam_media::profiles::ALL {
        println!("{}\t{}\t{}", profile.name, profile.role, profile.op_hash());
    }
}
