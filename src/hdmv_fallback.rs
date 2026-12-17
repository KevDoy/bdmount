//! Region-free HDMV `index.bdmv` and `MovieObject.bdmv` for a BD-J disc.
//!
//! Original `.m2ts` and `.mpls` files stay untouched. The generated movie
//! objects only `PlayPL` those playlists, so there is no PSR 19 / PSR 20 check.
//! `direct` auto-plays the main feature and lists the other large playlists as
//! titles. `menu` lists every playlist as a title and points Top Menu at title 1.
//! There is no synthetic button graphics; players use the HDMV title list.

use crate::movie_object::{MovieObject, MovieObjectFile, MovieObjects, NavigationCommand};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackKind {
    Direct,
    Menu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistRef {
    pub id: u16,
    /// Sum of the `.m2ts` files this playlist names, used to pick the feature.
    pub clip_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackDisc {
    pub index: Vec<u8>,
    pub movie_object: Vec<u8>,
    /// Playlist id that FirstPlayback plays.
    pub main_playlist: u16,
    pub titles: Vec<u16>,
}

pub fn playlist_id(file_name: &str) -> Option<u16> {
    let stem = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name);
    let stem = stem.split('.').next().unwrap_or(stem);
    if stem.len() == 5 && stem.bytes().all(|b| b.is_ascii_digit()) {
        stem.parse().ok()
    } else {
        None
    }
}

/// Clip ids named by a playlist (`00001M2TS` in the play-item).
pub fn referenced_clips(mpls: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 9 <= mpls.len() {
        if &mpls[i + 5..i + 9] == b"M2TS" && mpls[i..i + 5].iter().all(|b| b.is_ascii_digit()) {
            out.push(String::from_utf8_lossy(&mpls[i..i + 5]).into_owned());
            i += 9;
        } else {
            i += 1;
        }
    }
    out
}

pub fn choose_titles(playlists: &[PlaylistRef], kind: FallbackKind) -> Vec<PlaylistRef> {
    if playlists.is_empty() {
        return vec![PlaylistRef {
            id: 0,
            clip_bytes: 0,
        }];
    }
    let main = playlists
        .iter()
        .max_by_key(|p| (p.clip_bytes, p.id))
        .unwrap();
    let mut rest: Vec<PlaylistRef> = playlists
        .iter()
        .filter(|p| p.id != main.id)
        .cloned()
        .collect();
    rest.sort_by(|a, b| b.clip_bytes.cmp(&a.clip_bytes).then(a.id.cmp(&b.id)));
    let mut titles = vec![main.clone()];
    match kind {
        FallbackKind::Menu => titles.extend(rest),
        FallbackKind::Direct => {
            let cutoff = main.clip_bytes / 10;
            let extras: Vec<_> = rest
                .iter()
                .filter(|p| p.clip_bytes >= cutoff)
                .cloned()
                .collect();
            if extras.is_empty() {
                if let Some(next) = rest.first() {
                    titles.push(next.clone());
                }
            } else {
                titles.extend(extras);
            }
        }
    }
    titles
}

pub fn generate(playlists: &[PlaylistRef], version: &[u8; 4], kind: FallbackKind) -> FallbackDisc {
    let titles = choose_titles(playlists, kind);
    let main = titles[0].id;
    let movie_object = movie_object(&titles, version, kind);
    let index = index_bdmv(version, titles.len(), kind);
    FallbackDisc {
        index,
        movie_object,
        main_playlist: main,
        titles: titles.into_iter().map(|t| t.id).collect(),
    }
}

fn movie_object(titles: &[PlaylistRef], version: &[u8; 4], kind: FallbackKind) -> Vec<u8> {
    let mut objects = Vec::new();
    for title in titles {
        objects.push(MovieObject {
            header: 0,
            navigation_commands: vec![play_pl(title.id)],
        });
    }
    if kind == FallbackKind::Menu {
        objects.push(MovieObject {
            header: 0,
            navigation_commands: vec![jump_title(1)],
        });
    }
    let byte_len = movie_objects_len(&objects);
    let mut header = [0u8; 40];
    header[0..4].copy_from_slice(b"MOBJ");
    header[4..8].copy_from_slice(version);
    MovieObjectFile {
        header,
        movie_objects: MovieObjects {
            byte_len,
            reserved: [0; 4],
            movie_objects: objects,
        },
        extension_data: Vec::new(),
    }
    .serialize()
}

fn movie_objects_len(objects: &[MovieObject]) -> u32 {
    let mut n = 4u32 + 2; // reserved + count
    for object in objects {
        n += 4 + 12 * object.navigation_commands.len() as u32;
    }
    n
}

fn play_pl(id: u16) -> NavigationCommand {
    let mut raw = [0u8; 12];
    raw[0] = (1 << 5) | 2; // one operand, Branch / PlayList
    raw[1] = 0x80; // destination immediate
    raw[4..8].copy_from_slice(&(u32::from(id)).to_be_bytes());
    NavigationCommand::from_bytes(&raw).expect("PlayPL encodes")
}

fn jump_title(title: u16) -> NavigationCommand {
    let mut raw = [0u8; 12];
    raw[0] = (1 << 5) | 1; // one operand, Branch / Jump subgroup
    raw[1] = 0x80 | 1; // immediate + JumpTitle
    raw[4..8].copy_from_slice(&(u32::from(title)).to_be_bytes());
    NavigationCommand::from_bytes(&raw).expect("JumpTitle encodes")
}

fn index_bdmv(version: &[u8; 4], ntitles: usize, kind: FallbackKind) -> Vec<u8> {
    // AppInfoBDMV is 38 bytes (length + 34). Indexes start at byte 78.
    let indexes_start = 78u32;
    let top_mobj: u16 = if kind == FallbackKind::Menu {
        ntitles as u16 // the extra JumpTitle object
    } else {
        0
    };
    let mut indexes = Vec::new();
    let index_len = (12 + 12 + 2 + 12 * ntitles) as u32;
    indexes.extend_from_slice(&index_len.to_be_bytes());
    indexes.extend_from_slice(&hdmv_object(0));
    indexes.extend_from_slice(&hdmv_object(top_mobj));
    indexes.extend_from_slice(&(ntitles as u16).to_be_bytes());
    for i in 0..ntitles {
        indexes.extend_from_slice(&hdmv_object(i as u16));
    }

    let mut file = vec![0u8; 40];
    file[0..4].copy_from_slice(b"INDX");
    file[4..8].copy_from_slice(version);
    file[8..12].copy_from_slice(&indexes_start.to_be_bytes());
    // extension start stays 0
    let mut app = Vec::new();
    app.extend_from_slice(&34u32.to_be_bytes());
    app.push(0); // output mode / content flag
    app.push(0x61); // 1080p, 23.976
    app.extend_from_slice(&[0u8; 32]);
    debug_assert_eq!(40 + app.len(), indexes_start as usize);
    file.extend_from_slice(&app);
    file.extend_from_slice(&indexes);
    file
}

fn hdmv_object(mobj: u16) -> [u8; 12] {
    let mut object = [0u8; 12];
    object[0] = 0x40; // HDMV, access type 0
    object[6..8].copy_from_slice(&mobj.to_be_bytes());
    object
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::movie_object::{MovieObjectFile, Operand};
    use crate::region::count_bdj_objects;

    fn sample() -> Vec<PlaylistRef> {
        vec![
            PlaylistRef {
                id: 1,
                clip_bytes: 100,
            },
            PlaylistRef {
                id: 50,
                clip_bytes: 5_000,
            },
            PlaylistRef {
                id: 8,
                clip_bytes: 4_000,
            },
        ]
    }

    #[test]
    fn direct_autoplays_the_largest_playlist_and_lists_other_features() {
        let disc = generate(&sample(), b"0200", FallbackKind::Direct);
        assert_eq!(disc.main_playlist, 50);
        assert_eq!(disc.titles, vec![50, 8]);
        assert_eq!(count_bdj_objects(&disc.index).unwrap(), 0);
        let file = MovieObjectFile::parse(&disc.movie_object).unwrap();
        assert_eq!(file.serialize(), disc.movie_object);
        assert_eq!(file.extension_start(), 0);
        let first = &file.movie_objects.movie_objects[0].navigation_commands[0];
        assert!(matches!(first.destination, Operand::Immediate(50)));
        assert!(!format!("{first:?}").contains("Psr"));
    }

    #[test]
    fn menu_lists_every_playlist_and_top_menu_jumps_to_title_1() {
        let disc = generate(&sample(), b"0300", FallbackKind::Menu);
        assert_eq!(disc.titles, vec![50, 8, 1]);
        assert_eq!(&disc.index[0..8], b"INDX0300");
        assert_eq!(&disc.movie_object[0..8], b"MOBJ0300");
        let file = MovieObjectFile::parse(&disc.movie_object).unwrap();
        assert_eq!(file.serialize(), disc.movie_object);
        let menu = file.movie_objects.movie_objects.last().unwrap();
        assert!(matches!(
            menu.navigation_commands[0].destination,
            Operand::Immediate(1)
        ));
        let indexes_at = u32::from_be_bytes(disc.index[8..12].try_into().unwrap()) as usize;
        let top = &disc.index[indexes_at + 4 + 12..indexes_at + 4 + 24];
        assert_eq!(top[0] >> 6, 1, "Top Menu is HDMV");
        let mobj = u16::from_be_bytes(top[6..8].try_into().unwrap());
        assert_eq!(mobj as usize, disc.titles.len());
    }

    #[test]
    fn clip_names_and_playlist_ids() {
        assert_eq!(playlist_id("BDMV/PLAYLIST/00042.mpls"), Some(42));
        assert_eq!(playlist_id("1.mpls"), None);
        let blob = b"xxxx00001M2TSyyyy00099M2TS";
        assert_eq!(
            referenced_clips(blob),
            vec!["00001".to_string(), "00099".to_string()]
        );
    }
}
