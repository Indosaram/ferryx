// `sqlx::migrate!("./memory_migrations")` embeds the migration files when the crate compiles, but cargo
// does not know they are inputs: a reused target kept a build without a newly added migration.
// Naming the folder makes any added, changed or removed migration rebuild the crate.
fn main() {
    println!("cargo:rerun-if-changed=memory_migrations");
}
