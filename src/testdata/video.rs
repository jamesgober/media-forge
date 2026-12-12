//! Synthetic video containers for tests and fuzz seeds: an MP4 phone clip
//! (portrait HEVC with HLG colour, AAC, a location) and a WebM (VP9 HDR10,
//! Opus). Headers and sample tables only; there are no frames.

/// MP4 and MOV boxes.
pub mod mp4 {
    /// A box: size, type, body.
    #[must_use]
    pub fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    /// A full box: version and flags, then the body.
    #[must_use]
    pub fn make_full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut b = vec![version];
        b.extend_from_slice(&flags.to_be_bytes()[1..]);
        b.extend_from_slice(body);
        make_box(kind, &b)
    }

    /// A version 0 movie header.
    #[must_use]
    pub fn mvhd(scale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(&scale.to_be_bytes());
        b.extend_from_slice(&duration.to_be_bytes());
        b.extend_from_slice(&[0u8; 80]);
        make_full_box(b"mvhd", 0, 0, &b)
    }

    /// A version 0 track header with the matrix's first row and a size.
    #[must_use]
    pub fn tkhd(matrix_ab: (i32, i32), w: u32, h: u32) -> Vec<u8> {
        let mut b = vec![0u8; 20 + 16];
        let (a, bb) = matrix_ab;
        let m = [a, bb, 0, -bb, a, 0, 0, 0, 0x4000_0000];
        for v in m {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b.extend_from_slice(&(w << 16).to_be_bytes());
        b.extend_from_slice(&(h << 16).to_be_bytes());
        make_full_box(b"tkhd", 0, 3, &b)
    }

    /// A version 0 media header.
    #[must_use]
    pub fn mdhd(scale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(&scale.to_be_bytes());
        b.extend_from_slice(&duration.to_be_bytes());
        b.extend_from_slice(&[0u8; 4]);
        make_full_box(b"mdhd", 0, 0, &b)
    }

    /// A handler box of the given type (`vide`, `soun`).
    #[must_use]
    pub fn hdlr(kind: &[u8; 4]) -> Vec<u8> {
        let mut b = vec![0u8; 4];
        b.extend_from_slice(kind);
        b.extend_from_slice(&[0u8; 13]);
        make_full_box(b"hdlr", 0, 0, &b)
    }

    /// A visual sample entry with child boxes.
    #[must_use]
    pub fn visual(fourcc: &[u8; 4], w: u16, h: u16, children: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 24];
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[0u8; 50]);
        b.extend_from_slice(children);
        make_box(fourcc, &b)
    }

    /// An audio sample entry (version 0).
    #[must_use]
    pub fn audio(fourcc: &[u8; 4], channels: u16, rate: u32) -> Vec<u8> {
        let mut b = vec![0u8; 16];
        b.extend_from_slice(&channels.to_be_bytes());
        b.extend_from_slice(&16u16.to_be_bytes());
        b.extend_from_slice(&[0u8; 4]);
        b.extend_from_slice(&(rate << 16).to_be_bytes());
        make_box(fourcc, &b)
    }

    /// A sample table: one sample entry and a time-to-sample table.
    #[must_use]
    pub fn stbl(entry: &[u8], stts: &[(u32, u32)]) -> Vec<u8> {
        let mut sd = 1u32.to_be_bytes().to_vec();
        sd.extend_from_slice(entry);
        let mut ts = (stts.len() as u32).to_be_bytes().to_vec();
        for (n, d) in stts {
            ts.extend_from_slice(&n.to_be_bytes());
            ts.extend_from_slice(&d.to_be_bytes());
        }
        let mut body = make_full_box(b"stsd", 0, 0, &sd);
        body.extend(make_full_box(b"stts", 0, 0, &ts));
        make_box(b"stbl", &body)
    }

    /// A track from its header, handler, timing and sample table.
    #[must_use]
    pub fn trak(tk: Vec<u8>, kind: &[u8; 4], scale: u32, dur: u32, stbl: Vec<u8>) -> Vec<u8> {
        let mut mdia = mdhd(scale, dur);
        mdia.extend(hdlr(kind));
        mdia.extend(make_box(b"minf", &stbl));
        let mut t = tk;
        t.extend(make_box(b"mdia", &mdia));
        make_box(b"trak", &t)
    }

    /// A phone clip: portrait HEVC with HLG colour at 30 fps, AAC stereo, a
    /// location in the user data.
    #[must_use]
    pub fn phone_clip(moov_first: bool) -> Vec<u8> {
        let colr = {
            let mut c = b"nclx".to_vec();
            c.extend_from_slice(&9u16.to_be_bytes());
            c.extend_from_slice(&18u16.to_be_bytes());
            c.extend_from_slice(&9u16.to_be_bytes());
            c.push(0);
            make_box(b"colr", &c)
        };
        let video = trak(
            tkhd((0, 0x1_0000), 1920, 1080),
            b"vide",
            600,
            6000,
            stbl(&visual(b"hvc1", 1920, 1080, &colr), &[(300, 20)]),
        );
        let sound = trak(
            tkhd((0x1_0000, 0), 0, 0),
            b"soun",
            44_100,
            441_000,
            stbl(&audio(b"mp4a", 2, 44_100), &[(431, 1024)]),
        );
        let mut moov = mvhd(1000, 10_000);
        moov.extend(video);
        moov.extend(sound);
        let mut udta = make_box(b"\xA9xyz", b"\x00\x12\x15\xc7+51.5074-000.1278/");
        udta = make_box(b"udta", &udta);
        moov.extend(udta);
        let moov = make_box(b"moov", &moov);
        let mut ftyp = b"qt  ".to_vec();
        ftyp.extend_from_slice(&[0, 0, 0, 0]);
        ftyp.extend_from_slice(b"qt  ");
        let mut f = make_box(b"ftyp", &ftyp);
        let mdat = make_box(b"mdat", &[0u8; 64]);
        if moov_first {
            f.extend(moov);
            f.extend(mdat);
        } else {
            f.extend(mdat);
            f.extend(moov);
        }
        f
    }
}

/// Matroska and WebM elements.
pub mod webm {
    const EBML: u32 = 0x1A45_DFA3;
    const DOC_TYPE: u32 = 0x4282;
    const SEGMENT: u32 = 0x1853_8067;
    const SEEK_HEAD: u32 = 0x114D_9B74;
    const SEEK: u32 = 0x4DBB;
    const SEEK_ID: u32 = 0x53AB;
    const SEEK_POSITION: u32 = 0x53AC;
    const INFO: u32 = 0x1549_A966;
    const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    const DURATION: u32 = 0x4489;
    const TRACKS: u32 = 0x1654_AE6B;
    const TRACK_ENTRY: u32 = 0xAE;
    const TRACK_TYPE: u32 = 0x83;
    const CODEC_ID: u32 = 0x86;
    const DEFAULT_DURATION: u32 = 0x23_E383;
    const VIDEO: u32 = 0xE0;
    const PIXEL_WIDTH: u32 = 0xB0;
    const PIXEL_HEIGHT: u32 = 0xBA;
    const COLOUR: u32 = 0x55B0;
    const MATRIX: u32 = 0x55B1;
    const RANGE: u32 = 0x55B9;
    const TRANSFER: u32 = 0x55BA;
    const PRIMARIES: u32 = 0x55BB;
    const AUDIO: u32 = 0xE1;
    const SAMPLING_FREQUENCY: u32 = 0xB5;
    const CHANNELS: u32 = 0x9F;
    const CLUSTER: u32 = 0x1F43_B675;

    /// An element with an 8-byte size (simple and always valid).
    #[must_use]
    pub fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut v: Vec<u8> = id
            .to_be_bytes()
            .iter()
            .copied()
            .skip_while(|b| *b == 0)
            .collect();
        v.push(0x01);
        v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }

    /// An unsigned integer element.
    #[must_use]
    pub fn uint_el(id: u32, v: u64) -> Vec<u8> {
        el(id, &v.to_be_bytes())
    }

    /// An EBML header with the given document type.
    #[must_use]
    pub fn header(doc: &[u8]) -> Vec<u8> {
        el(EBML, &el(DOC_TYPE, doc))
    }

    /// `Info` with a duration in milliseconds.
    #[must_use]
    pub fn info(ms: f64) -> Vec<u8> {
        let mut b = uint_el(TIMESTAMP_SCALE, 1_000_000);
        b.extend(el(DURATION, &ms.to_be_bytes()));
        el(INFO, &b)
    }

    /// `Tracks`: VP9 3840 x 2160 HDR10 at 23.976 fps and Opus stereo.
    #[must_use]
    pub fn tracks() -> Vec<u8> {
        let mut colour = uint_el(PRIMARIES, 9);
        colour.extend(uint_el(TRANSFER, 16));
        colour.extend(uint_el(MATRIX, 9));
        colour.extend(uint_el(RANGE, 1));
        let mut video = uint_el(PIXEL_WIDTH, 3840);
        video.extend(uint_el(PIXEL_HEIGHT, 2160));
        video.extend(el(COLOUR, &colour));
        let mut v = uint_el(TRACK_TYPE, 1);
        v.extend(el(CODEC_ID, b"V_VP9"));
        v.extend(uint_el(DEFAULT_DURATION, 41_708_333));
        v.extend(el(VIDEO, &video));
        let mut audio = el(SAMPLING_FREQUENCY, &48_000f32.to_be_bytes());
        audio.extend(uint_el(CHANNELS, 2));
        let mut a = uint_el(TRACK_TYPE, 2);
        a.extend(el(CODEC_ID, b"A_OPUS"));
        a.extend(el(AUDIO, &audio));
        let mut t = el(TRACK_ENTRY, &v);
        t.extend(el(TRACK_ENTRY, &a));
        el(TRACKS, &t)
    }

    #[must_use]
    pub fn webm(tracks_after_cluster: bool) -> Vec<u8> {
        let cluster = el(CLUSTER, &[0xE7, 0x81, 0x00]);
        let mut seg = Vec::new();
        if tracks_after_cluster {
            // Seek head first, with the position of Tracks after the cluster.
            let info = info(12_345.0);
            let probe_len = |pos: u64| {
                let mut s = el(SEEK_ID, &TRACKS.to_be_bytes());
                s.extend(uint_el(SEEK_POSITION, pos));
                el(SEEK_HEAD, &el(SEEK, &s))
            };
            let head_len = probe_len(0).len() as u64;
            let pos = head_len + info.len() as u64 + cluster.len() as u64;
            seg.extend(probe_len(pos));
            seg.extend(info);
            seg.extend(cluster);
            seg.extend(tracks());
        } else {
            seg.extend(info(12_345.0));
            seg.extend(tracks());
            seg.extend(cluster);
        }
        let mut f = header(b"webm");
        f.extend(el(SEGMENT, &seg));
        f
    }
}
