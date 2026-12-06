//! Eporner-specific session/cookie behavior for Flatline.
//!
//! Layer 1 source capability: owns only the Eporner deviations from the
//! generic web-session flow and is wired in by the composition root.

use media_model::Service;
use url::Url;
use web_session::Source;

/// The Eporner source plugin.
#[derive(Debug, Clone, Copy, Default)]
pub struct Eporner;

/// The singleton Eporner source used by the internal plugin registry.
pub static SOURCE: Eporner = Eporner;

impl Source for Eporner {
    fn service(&self) -> Service {
        Service::Eporner
    }

    fn matches_url(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        host_is(&host, "eporner.com")
    }

    fn cookie_file_name(&self) -> &'static str {
        "cookies-eporner.txt"
    }

    fn base_domains(&self) -> &'static [&'static str] {
        &["eporner.com"]
    }

    fn own_domains(&self) -> &'static [&'static str] {
        &["eporner.com"]
    }

    fn home_url(&self) -> Url {
        Url::parse("https://www.eporner.com/").expect("valid constant URL")
    }

    fn login_url(&self) -> Url {
        Url::parse("https://www.eporner.com/").expect("valid constant URL")
    }

    fn check_url(&self) -> Url {
        Url::parse("https://www.eporner.com/").expect("valid constant URL")
    }

    fn is_signed_in_location(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        host_is(&host, "eporner.com")
    }

    fn challenge_phrases(&self) -> &'static [&'static str] {
        &[
            "authorization failed",
            "unable to extract hash",
            "verify your age",
            "due to legal requirements in your country",
            "cookies are required",
        ]
    }

    fn requires_login(&self) -> bool {
        false
    }

    fn always_refresh_cookies(&self) -> bool {
        true
    }

    fn use_cached_resolution(&self) -> bool {
        false
    }
}

/// Whether a URL belongs to Eporner.
pub fn matches_url(url: &str) -> bool {
    SOURCE.matches_url(url)
}

fn host_is(host: &str, base: &str) -> bool {
    host == base || host.ends_with(&format!(".{base}"))
}

#[cfg(test)]
mod tests {
    use super::{Eporner, matches_url};
    use media_model::Service;
    use web_session::Source;

    #[test]
    fn eporner_hosts_are_recognised() {
        for url in [
            "https://www.eporner.com/video-abc123/title/",
            "https://eporner.com/hd-porn/abc123/title/",
            "https://www.eporner.com/embed/abc123/",
        ] {
            assert!(matches_url(url), "{url}");
            assert_eq!(Eporner.service(), Service::Eporner);
        }
    }

    #[test]
    fn lookalike_hosts_are_not_recognised() {
        for url in [
            "https://noteporner.com/video/1",
            "https://eporner.com.example.org/video/1",
            "file:///video.mp4",
        ] {
            assert!(!matches_url(url), "{url}");
        }
    }

    #[test]
    fn cookie_file_name_is_stable() {
        assert_eq!(Eporner.cookie_file_name(), "cookies-eporner.txt");
    }

    #[test]
    fn eporner_uses_cookie_harvest_without_login() {
        assert!(!Eporner.requires_login());
        assert!(Eporner.always_refresh_cookies());
        assert!(!Eporner.use_cached_resolution());
    }
}
