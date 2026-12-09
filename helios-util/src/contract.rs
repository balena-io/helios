//! Shared definitions for device and service contracts

/// Contract type of an OCI runtime, with the slugified runtime name as the slug
pub const CONTAINER_RUNTIME: &str = "sw.oci-runtime";

/// Contract type of the Docker API served by the container engine, with the API version as
/// the contract version
pub const DOCKER_API: &str = "sw.docker-api";

/// Contract type of access to the remote API from a service, with `remote-api` as the slug
pub const REMOTE_API: &str = "sw.remote-api";

/// Slug of the [`REMOTE_API`] contract
pub const BALENA_API_SLUG: &str = "balena-api";

/// Convert a name into a slug, e.g. `balenaOS` into `balena-os`
///
/// Runs of characters a slug does not allow become a single `-`, which is
/// also trimmed from both ends. The result can still be invalid, e.g. if empty
/// or starting with a digit.
pub fn slugify(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut prev: Option<char> = None;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '+' {
            if c.is_ascii_uppercase()
                && prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
            {
                slug.push('-');
            }
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        prev = Some(c);
    }
    slug.truncate(slug.trim_end_matches('-').len());
    slug
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_names() {
        assert_eq!(slugify("balenaOS"), "balena-os");
        assert_eq!(slugify("Balena Cloud OS"), "balena-cloud-os");
        assert_eq!(slugify("  Ubuntu  Server "), "ubuntu-server");
        assert_eq!(slugify("debian"), "debian");
    }

    #[test]
    fn replaces_characters_a_slug_does_not_allow() {
        assert_eq!(slugify("Debian GNU/Linux"), "debian-gnu-linux");
        assert_eq!(slugify("Foo (bar)"), "foo-bar");
        assert_eq!(slugify("balenaOS!"), "balena-os");
        assert_eq!(slugify("_os"), "os");
        assert_eq!(slugify("éOS"), "os");
        assert_eq!(slugify("a - b"), "a-b");
        assert_eq!(slugify("my_runtime"), "my-runtime");
    }

    #[test]
    fn keeps_dots_and_plus() {
        assert_eq!(slugify("io.containerd.runc.v2"), "io.containerd.runc.v2");
        assert_eq!(slugify("os.v2+x"), "os.v2+x");
    }
}
