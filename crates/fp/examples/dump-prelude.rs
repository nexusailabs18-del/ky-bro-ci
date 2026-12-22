fn main() {
    let persona = fp::persona::Persona::from_profile(
        fp::persona::PersonaProfile::Chrome131Win11, 0xDEADBEEFDEADBEEF);
    print!("{}", fp::prelude::fingerprint_prelude(&persona));
}
