//! Which published file of each tool fits a system (spec `2026-11-07-linux-design.md`):
//! Windows x86_64 (also used on Windows on ARM, through emulation), Linux x86_64 and Linux
//! aarch64 (e.g. a Raspberry Pi 5 with a 64-bit system). Other systems have no downloads; the
//! owner points `FFMPEG_PATH` etc. at programs installed some other way.

use std::fmt;

use super::Tool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    pub os: Os,
    pub arch: Arch,
}

/// The BtbN FFmpeg-Builds release the ffmpeg files come from: a month's last automatic
/// build (those stay published), master N-128227.
pub const FFMPEG_RELEASE: &str = "autobuild-2026-10-31-12-59";
/// The Deno release.
pub const DENO_RELEASE: &str = "v2.9.8";
/// The cloudflared release.
pub const CLOUDFLARED_RELEASE: &str = "2026.11.2";

/// Where the checksum of a published file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SumsSource {
    /// A sums file with this name next to the download (yt-dlp's latest release).
    File(&'static str),
    /// The SHA-256 of the pinned release's file, written in this program.
    Pinned(&'static str),
}

/// One published file of a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asset {
    pub file: &'static str,
    pub sums: SumsSource,
}

impl Platform {
    pub const WINDOWS_X64: Platform = Platform {
        os: Os::Windows,
        arch: Arch::X86_64,
    };
    pub const LINUX_X64: Platform = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };
    pub const LINUX_ARM64: Platform = Platform {
        os: Os::Linux,
        arch: Arch::Aarch64,
    };

    /// The system this program was built for.
    pub const fn current() -> Platform {
        let os = if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            Os::Other
        };
        let arch = if cfg!(target_arch = "x86_64") {
            Arch::X86_64
        } else if cfg!(target_arch = "aarch64") {
            Arch::Aarch64
        } else {
            Arch::Other
        };
        Platform { os, arch }
    }

    /// `.exe` on Windows, nothing elsewhere.
    pub const fn exe_suffix(self) -> &'static str {
        match self.os {
            Os::Windows => ".exe",
            _ => "",
        }
    }

    /// The ffmpeg build keeps its libraries next to the programs (Windows shared build);
    /// the Linux builds are static.
    pub fn shared_ffmpeg(self) -> bool {
        self.os == Os::Windows
    }

    /// The file to download for `tool`; `None`: nothing is published for this system.
    ///
    /// ffmpeg, Deno and cloudflared are pinned to one release ([`FFMPEG_RELEASE`],
    /// [`DENO_RELEASE`], [`CLOUDFLARED_RELEASE`]) with its SHA-256 written here, and are bumped
    /// on purpose (a changed or replaced file never installs). yt-dlp follows its latest
    /// release (sites change too often for a pin), checked against its published sums.
    pub fn asset(self, tool: Tool) -> Option<Asset> {
        use Arch::{Aarch64, X86_64};
        use SumsSource::{File, Pinned};
        let asset = |file, sums| Some(Asset { file, sums });
        match (self.os, self.arch, tool) {
            // Windows: the x64 programs (Windows on ARM runs them emulated).
            (Os::Windows, _, Tool::YtDlp) => asset("yt-dlp.exe", File("SHA2-256SUMS")),
            (Os::Windows, _, Tool::Ffmpeg) => asset(
                "ffmpeg-N-128227-g4811625b5f-win64-gpl-shared.zip",
                Pinned("3b1a38912999da560d048ccd91590c7e04dc73b75e478300c1053dce8b0689a6"),
            ),
            (Os::Windows, _, Tool::Deno) => asset(
                "deno-x86_64-pc-windows-msvc.zip",
                Pinned("cba84b26e0df5ae7f74fc66b86a95b866872a86292ebd84fa1e959927edd93bf"),
            ),
            (Os::Windows, _, Tool::Cloudflared) => asset(
                "cloudflared-windows-amd64.exe",
                Pinned("555b46c85582461d189cac30d14ad05480d612613801be9f110b8ce08c5b2113"),
            ),
            (Os::Linux, X86_64, Tool::YtDlp) => asset("yt-dlp_linux", File("SHA2-256SUMS")),
            (Os::Linux, Aarch64, Tool::YtDlp) => {
                asset("yt-dlp_linux_aarch64", File("SHA2-256SUMS"))
            }
            (Os::Linux, X86_64, Tool::Ffmpeg) => asset(
                "ffmpeg-N-128227-g4811625b5f-linux64-gpl.tar.xz",
                Pinned("67929be39bbb696f41d3295686597a439aeac902f61d82be660ccc1453c1fdfb"),
            ),
            (Os::Linux, Aarch64, Tool::Ffmpeg) => asset(
                "ffmpeg-N-128227-g4811625b5f-linuxarm64-gpl.tar.xz",
                Pinned("9064bc53f3b268865f5a5370c9f7e98d86bbdde5820ec7f6928df2beaa1d586e"),
            ),
            (Os::Linux, X86_64, Tool::Deno) => asset(
                "deno-x86_64-unknown-linux-gnu.zip",
                Pinned("e890975bc2549807bbcc0b584ffafda72cc7c93349dd99c80483dd784f6c4609"),
            ),
            (Os::Linux, Aarch64, Tool::Deno) => asset(
                "deno-aarch64-unknown-linux-gnu.zip",
                Pinned("d49596c20b9788cf8f5d8ddf644103d4bde56ed239753f0bdb92ba9361d51905"),
            ),
            (Os::Linux, X86_64, Tool::Cloudflared) => asset(
                "cloudflared-linux-amd64",
                Pinned("56f13335143ec0e22772963290683a84a04114a35ec64cbc794a4d39ff9bb8cf"),
            ),
            (Os::Linux, Aarch64, Tool::Cloudflared) => asset(
                "cloudflared-linux-arm64",
                Pinned("04a7b7f08bce85d56b26ffe1fdbfbb21a074495a363d16f0783c40e25b5c5281"),
            ),
            _ => None,
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let os = match self.os {
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::Other => std::env::consts::OS,
        };
        let arch = match self.arch {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
            Arch::Other => std::env::consts::ARCH,
        };
        write!(f, "{os}-{arch}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(p: Platform) -> Vec<Option<&'static str>> {
        Tool::ALL
            .into_iter()
            .map(|t| p.asset(t).map(|a| a.file))
            .collect()
    }

    #[test]
    fn every_supported_platform_has_all_four_tools() {
        assert_eq!(
            files(Platform::WINDOWS_X64),
            [
                Some("yt-dlp.exe"),
                Some("ffmpeg-N-128227-g4811625b5f-win64-gpl-shared.zip"),
                Some("deno-x86_64-pc-windows-msvc.zip"),
                Some("cloudflared-windows-amd64.exe"),
            ]
        );
        assert_eq!(
            files(Platform::LINUX_X64),
            [
                Some("yt-dlp_linux"),
                Some("ffmpeg-N-128227-g4811625b5f-linux64-gpl.tar.xz"),
                Some("deno-x86_64-unknown-linux-gnu.zip"),
                Some("cloudflared-linux-amd64"),
            ]
        );
        assert_eq!(
            files(Platform::LINUX_ARM64),
            [
                Some("yt-dlp_linux_aarch64"),
                Some("ffmpeg-N-128227-g4811625b5f-linuxarm64-gpl.tar.xz"),
                Some("deno-aarch64-unknown-linux-gnu.zip"),
                Some("cloudflared-linux-arm64"),
            ]
        );
    }

    #[test]
    fn ytdlp_is_checked_against_its_sums_and_the_rest_is_pinned() {
        let p = Platform::LINUX_ARM64;
        assert_eq!(
            p.asset(Tool::YtDlp).unwrap().sums,
            SumsSource::File("SHA2-256SUMS")
        );
        // Every other tool on every system: a SHA-256 written here.
        for platform in [
            Platform::WINDOWS_X64,
            Platform::LINUX_X64,
            Platform::LINUX_ARM64,
        ] {
            for tool in [Tool::Ffmpeg, Tool::Deno, Tool::Cloudflared] {
                let SumsSource::Pinned(sum) = platform.asset(tool).unwrap().sums else {
                    panic!("{tool:?} on {platform} is not pinned");
                };
                assert_eq!(sum.len(), 64);
                assert!(
                    sum.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                );
            }
        }
    }

    #[test]
    fn other_systems_have_no_downloads() {
        let p = Platform {
            os: Os::Linux,
            arch: Arch::Other,
        };
        assert_eq!(files(p), [None, None, None, None]);
        let p = Platform {
            os: Os::Other,
            arch: Arch::X86_64,
        };
        assert_eq!(files(p), [None, None, None, None]);
        // Windows on ARM runs the x64 programs.
        let p = Platform {
            os: Os::Windows,
            arch: Arch::Aarch64,
        };
        assert_eq!(files(p), files(Platform::WINDOWS_X64));
    }

    #[test]
    fn names_and_suffixes() {
        assert_eq!(Platform::WINDOWS_X64.exe_suffix(), ".exe");
        assert_eq!(Platform::LINUX_X64.exe_suffix(), "");
        assert!(Platform::WINDOWS_X64.shared_ffmpeg());
        assert!(!Platform::LINUX_ARM64.shared_ffmpeg());
        assert_eq!(Platform::LINUX_ARM64.to_string(), "linux-aarch64");
        assert_eq!(Platform::WINDOWS_X64.to_string(), "windows-x86_64");
        assert_eq!(
            Platform::current().exe_suffix(),
            std::env::consts::EXE_SUFFIX
        );
    }
}
