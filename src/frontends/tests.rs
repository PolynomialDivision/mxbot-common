//! Each frontend's routes by example: a link people share, and the path on the frontend
//! (`None`: no alternative). The paths were read from the frontends' routers.

use super::*;

const BASE: &str = "https://alt.example";

/// The same content as `url` on the instance of `frontend` at `base`.
fn rewrite(url: &Url, frontend: Frontend, base: &Url) -> Option<Url> {
    let base = base.clone();
    Instance { frontend, base }.address(&recognise(url)?)
}

/// The path and query `source` becomes on `frontend`.
fn to(frontend: Frontend, source: &str) -> Option<String> {
    let base = Url::parse(BASE).unwrap();
    let target = rewrite(&Url::parse(source).ok()?, frontend, &base)?;
    Some(target.as_str().strip_prefix(BASE).unwrap().to_owned())
}

type Cases = &'static [(&'static str, Option<&'static str>)];

fn check(frontend: Frontend, cases: Cases) {
    for (source, expected) in cases {
        assert_eq!(
            to(frontend, source).as_deref(),
            *expected,
            "{source} on {frontend:?}"
        );
    }
}

const INSTAGRAM: Cases = &[
    (
        "https://www.instagram.com/p/CxYz_1-AbC/",
        Some("/p/CxYz_1-AbC"),
    ),
    (
        "https://www.instagram.com/reel/ABC123/?igsh=MWx0cmFjaw==",
        Some("/reel/ABC123"),
    ),
    ("https://instagram.com/reels/ABC123/", Some("/reel/ABC123")),
    // Kittygram answers /tv/ with 404 and shows the shortcode at /p/
    ("https://www.instagram.com/tv/ABC123/", Some("/p/ABC123")),
    (
        "https://www.instagram.com/some.user_1/p/ABC123/?img_index=3",
        Some("/p/ABC123"),
    ),
    (
        "https://www.instagram.com/some.user_1/reel/ABC123",
        Some("/reel/ABC123"),
    ),
    (
        "https://www.instagram.com/some.user_1/",
        Some("/some.user_1"),
    ),
    (
        "https://www.instagram.com/some.user_1?igsh=abc&utm_source=qr",
        Some("/some.user_1"),
    ),
    (
        "https://www.instagram.com/some.user_1/reels/",
        Some("/some.user_1/reels"),
    ),
    ("http://m.instagram.com/p/ABC123", Some("/p/ABC123")),
    ("https://instagr.am/p/ABC123/", Some("/p/ABC123")),
    (
        "https://WWW.INSTAGRAM.COM/p/ABC123/#comments",
        Some("/p/ABC123"),
    ),
    // not content, not supported, or not what it seems
    ("https://www.instagram.com/", None),
    ("https://www.instagram.com/explore/", None),
    ("https://www.instagram.com/explore/tags/frog/", None),
    (
        "https://www.instagram.com/stories/some.user_1/3141592653589793238/",
        None,
    ),
    (
        "https://www.instagram.com/stories/highlights/17900000000000000/",
        None,
    ),
    ("https://www.instagram.com/share/reel/BAbCdEfGhI", None),
    ("https://www.instagram.com/share/p/BAbCdEfGhI/", None),
    ("https://www.instagram.com/s/aGlnaGxpZ2h0OjE3OTAw", None),
    ("https://www.instagram.com/accounts/login/", None),
    ("https://www.instagram.com/direct/inbox/", None),
    ("https://www.instagram.com/p/", None),
    ("https://www.instagram.com/p/ABC%2F123/", None),
    ("https://www.instagram.com/p/ABC123/extra/more", None),
    ("https://www.instagram.com/p//ABC123", None),
    ("https://www.instagram.com/some.user_1/tagged/", None),
    ("https://www.instagram.com/s%C3%B6me/", None),
    ("https://www.instagram.com.evil.example/p/ABC123/", None),
    ("https://evil.example/www.instagram.com/p/ABC123", None),
    ("https://notinstagram.com/p/ABC123", None),
    ("https://www.instagram.com:8443/p/ABC123/", None),
    ("https://user@www.instagram.com/p/ABC123/", None),
    ("https://user:secret@www.instagram.com/p/ABC123/", None),
    ("ftp://www.instagram.com/p/ABC123/", None),
    ("https://www.instagram.com./p/ABC123/", None),
    ("https://www.ınstagram.com/p/ABC123/", None),
    ("https://www.instagram.com/p/../accounts/ABC123", None),
    ("https://www.instagram.com/.../", None),
    ("https://www.instagram.com/_/", None),
];

const TWITTER: Cases = &[
    (
        "https://twitter.com/jack/status/20",
        Some("/jack/status/20"),
    ),
    (
        "https://x.com/jack/status/1234567890123456789?s=20&t=AbCdEfGh",
        Some("/jack/status/1234567890123456789"),
    ),
    (
        "https://mobile.twitter.com/jack/status/20/photo/1",
        Some("/jack/status/20"),
    ),
    (
        "https://x.com/jack/status/20/video/1",
        Some("/jack/status/20"),
    ),
    (
        "https://twitter.com/jack/statuses/20",
        Some("/jack/status/20"),
    ),
    ("https://x.com/i/status/20", Some("/i/status/20")),
    ("https://twitter.com/i/web/status/20", Some("/i/status/20")),
    ("https://x.com/jack", Some("/jack")),
    ("https://x.com/jack/with_replies", Some("/jack")),
    ("https://www.x.com/jack/media", Some("/jack")),
    ("https://x.com/jack?ref_src=twsrc%5Etfw", Some("/jack")),
    ("https://x.com/home", None),
    ("https://x.com/explore", None),
    ("https://x.com/search?q=frog", None),
    ("https://x.com/i/lists/123", None),
    ("https://x.com/i/spaces/1abc", None),
    ("https://x.com/hashtag/frog", None),
    ("https://x.com/jack/status/abc", None),
    ("https://x.com/jack/status/12345678901234567890", None),
    ("https://x.com/jack/status/20/photo/1/extra", None),
    ("https://x.com/jack/lists", None),
    ("https://x.com/intent/tweet?text=x", None),
    ("https://x.com/settings/account", None),
    ("https://x.com/way_too_long_user_name/status/20", None),
    ("https://t.co/AbCdEf", None),
    ("https://pbs.twimg.com/media/AbCdEf.jpg", None),
    ("https://x.com.evil.example/jack/status/20", None),
];

const YOUTUBE: Cases = &[
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://youtu.be/dQw4w9WgXcQ?si=TrackingId123",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://youtu.be/dQw4w9WgXcQ?t=43",
        Some("/watch?v=dQw4w9WgXcQ&t=43"),
    ),
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s&feature=share",
        Some("/watch?v=dQw4w9WgXcQ&t=90"),
    ),
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1h2m3s",
        Some("/watch?v=dQw4w9WgXcQ&t=3723"),
    ),
    (
        "https://m.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc_123-xyz&index=4&pp=iAQB",
        Some("/watch?v=dQw4w9WgXcQ&list=PLabc_123-xyz&index=4"),
    ),
    (
        "https://www.youtube.com/watch?feature=youtu.be&v=dQw4w9WgXcQ&app=desktop",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://www.youtube.com/shorts/dQw4w9WgXcQ?feature=share",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://www.youtube.com/live/dQw4w9WgXcQ?si=abc&t=120",
        Some("/watch?v=dQw4w9WgXcQ&t=120"),
    ),
    (
        "https://www.youtube.com/embed/dQw4w9WgXcQ?start=30",
        Some("/watch?v=dQw4w9WgXcQ&t=30"),
    ),
    (
        "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ",
        Some("/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ"),
    ),
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ#t=75",
        Some("/watch?v=dQw4w9WgXcQ&t=75"),
    ),
    // what is no time, or a place without its playlist, is left out
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=abc",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=0",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&index=3",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=%3Cscript%3E",
        Some("/watch?v=dQw4w9WgXcQ"),
    ),
    (
        "https://www.youtube.com/playlist?list=PLabc_123-xyz&si=x",
        Some("/playlist?list=PLabc_123-xyz"),
    ),
    (
        "https://www.youtube.com/embed/videoseries?list=PLabc_123-xyz",
        Some("/playlist?list=PLabc_123-xyz"),
    ),
    (
        "https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw",
        Some("/channel/UCuAXFkgsw1L7xaCfnd5JJOw"),
    ),
    (
        "https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw/videos",
        Some("/channel/UCuAXFkgsw1L7xaCfnd5JJOw"),
    ),
    ("https://www.youtube.com/@SomeHandle", Some("/@SomeHandle")),
    (
        "https://www.youtube.com/@Some.Handle-1/streams",
        Some("/@Some.Handle-1"),
    ),
    ("https://www.youtube.com/c/SomeName", Some("/c/SomeName")),
    (
        "https://www.youtube.com/user/SomeName/videos",
        Some("/user/SomeName"),
    ),
    (
        "https://www.youtube.com/clip/UgkxAbCdEfGhIjKlMnOpQrStUvWxYz012345",
        Some("/clip/UgkxAbCdEfGhIjKlMnOpQrStUvWxYz012345"),
    ),
    ("https://www.youtube.com/", None),
    ("https://www.youtube.com/watch", None),
    ("https://www.youtube.com/watch?v=short", None),
    (
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ&v=AAAAAAAAAAA",
        None,
    ),
    ("https://www.youtube.com/watch?v=dQw4w9WgXc%2F", None),
    ("https://www.youtube.com/results?search_query=frog", None),
    ("https://www.youtube.com/feed/subscriptions", None),
    ("https://www.youtube.com/post/UgkxAbCdEf", None),
    ("https://www.youtube.com/hashtag/frog", None),
    ("https://www.youtube.com/playlist", None),
    ("https://www.youtube.com/playlist?list=%3Cscript%3E", None),
    ("https://www.youtube.com/shorts/tooshort", None),
    ("https://www.youtube.com/channel/notachannelid", None),
    ("https://www.youtube.com/@", None),
    ("https://www.youtube.com/@S%C3%B6m%C3%A9", None),
    ("https://youtu.be/", None),
    ("https://youtu.be/dQw4w9WgXcQ/extra", None),
    ("https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ", None),
];

const REDDIT: Cases = &[
    (
        "https://www.reddit.com/r/rust/comments/1abcde/some_title_here/",
        Some("/r/rust/comments/1abcde"),
    ),
    (
        "https://old.reddit.com/r/rust/comments/1abcde/some_title/kxyz12/?context=3",
        Some("/r/rust/comments/1abcde/_/kxyz12?context=3"),
    ),
    (
        "https://www.reddit.com/r/rust/comments/1abcde/some_title/kxyz12/?utm_source=share&utm_medium=web3x&utm_name=web3xcss&utm_term=1&utm_content=share_button",
        Some("/r/rust/comments/1abcde/_/kxyz12"),
    ),
    ("https://reddit.com/r/rust/comments/1abcde", Some("/r/rust/comments/1abcde")),
    (
        "https://www.reddit.com/r/de/comments/1abcde/titel_mit_%C3%BCmlaut/",
        Some("/r/de/comments/1abcde"),
    ),
    (
        "https://np.reddit.com/r/rust/comments/1abcde/t/?rdt=12345&share_id=xyz&context=3",
        Some("/r/rust/comments/1abcde"),
    ),
    ("https://www.reddit.com/comments/1abcde", Some("/comments/1abcde")),
    ("https://redd.it/1abcde", Some("/comments/1abcde")),
    // Redlib answers /gallery/ with 404; Reddit itself redirects it to /comments/
    ("https://www.reddit.com/gallery/1abcde", Some("/comments/1abcde")),
    ("https://www.reddit.com/r/rust/s/AbCdEf1234", Some("/r/rust/s/AbCdEf1234")),
    ("https://www.reddit.com/r/rust/", Some("/r/rust")),
    ("https://www.reddit.com/user/some-user_1/", Some("/user/some-user_1")),
    ("https://www.reddit.com/u/some-user_1", Some("/user/some-user_1")),
    (
        "https://www.reddit.com/user/some-user_1/comments/1abcde/a_title/",
        Some("/user/some-user_1/comments/1abcde"),
    ),
    ("https://i.redd.it/abc123def456.jpg", Some("/img/abc123def456.jpg")),
    ("https://www.reddit.com/", None),
    ("https://www.reddit.com/r/rust/s/short", None),
    ("https://www.reddit.com/u/some-user_1/s/AbCdEf1234", None),
    ("https://www.reddit.com/r/rust/top/", None),
    ("https://www.reddit.com/r/rust/wiki/index", None),
    ("https://www.reddit.com/search?q=frog", None),
    ("https://www.reddit.com/poll/1abcde", None),
    ("https://www.reddit.com/r/rust/comments/", None),
    ("https://www.reddit.com/r/rust/comments/1abcde/t/kxyz12/extra", None),
    ("https://www.reddit.com/r/rust/comments/1ab%2Fcde", None),
    ("https://v.redd.it/abc123def456", None),
    ("https://preview.redd.it/abc123.jpg?width=640&s=0123abcd", None),
    ("https://i.redd.it/abc123.exe", None),
    ("https://i.redd.it/", None),
    ("https://redd.it/a/b", None),
];

const TIKTOK_VIDEO: &str = "https://www.tiktok.com/@some.user/video/7234567890123456789";

const PROXITOK: Cases = &[
    (
        "https://www.tiktok.com/@some.user/video/7234567890123456789?is_from_webapp=1&sender_device=pc",
        Some("/@some.user/video/7234567890123456789"),
    ),
    (
        "https://m.tiktok.com/@some.user/video/7234567890123456789",
        Some("/@some.user/video/7234567890123456789"),
    ),
    ("https://www.tiktok.com/@some.user?lang=de", Some("/@some.user")),
    ("https://www.tiktok.com/t/ZTabc123/", Some("/t/ZTabc123")),
    ("https://vm.tiktok.com/ZMabc123/", Some("/@placeholder/video/ZMabc123")),
    ("https://vt.tiktok.com/ZSabc123/", Some("/@placeholder/video/ZSabc123")),
    ("https://www.tiktok.com/", None),
    ("https://www.tiktok.com/@some.user/photo/7234567890123456789", None),
    ("https://www.tiktok.com/@some.user/video/abc", None),
    ("https://www.tiktok.com/@some.user/live", None),
    ("https://www.tiktok.com/tag/frog", None),
    ("https://www.tiktok.com/music/some-song-7234567890", None),
    ("https://www.tiktok.com/discover", None),
    ("https://www.tiktok.com/some.user", None),
    ("https://vm.tiktok.com/", None),
    ("https://vm.tiktok.com/a/b", None),
    ("https://vm.tiktok.com/ZM%2Fabc", None),
];

const TOKAI: Cases = &[
    (TIKTOK_VIDEO, Some("/@some.user/video/7234567890123456789")),
    ("https://vm.tiktok.com/ZMabc123/", Some("/ZMabc123")),
    // the other two short forms carry codes of the same list: Tokai resolves them the same way
    ("https://vt.tiktok.com/ZSabc123/", Some("/ZSabc123")),
    ("https://www.tiktok.com/t/ZTabc123/", Some("/ZTabc123")),
    // videos only
    ("https://www.tiktok.com/@some.user", None),
];

const IMGUR: Cases = &[
    ("https://imgur.com/AbCd123", Some("/AbCd123")),
    ("https://m.imgur.com/AbCd1", Some("/AbCd1")),
    ("https://imgur.com/a/AbCd123", Some("/a/AbCd123")),
    (
        "https://imgur.com/a/some-title-here-AbCd123",
        Some("/a/AbCd123"),
    ),
    (
        "https://imgur.com/gallery/AbCd123",
        Some("/gallery/AbCd123"),
    ),
    (
        "https://imgur.com/gallery/a-cute-frog-AbCd123",
        Some("/gallery/AbCd123"),
    ),
    ("https://imgur.com/t/aww/AbCd123", Some("/gallery/AbCd123")),
    ("https://i.imgur.com/AbCd123.jpg", Some("/AbCd123.jpg")),
    ("https://i.imgur.com/AbCd123.mp4", Some("/AbCd123.mp4")),
    ("https://i.imgur.com/AbCd123.gifv", Some("/AbCd123.gifv")),
    ("https://i.imgur.com/AbCd123h.jpg?1", Some("/AbCd123h.jpg")),
    ("https://imgur.com/AbCd123.png", Some("/AbCd123.png")),
    ("https://imgur.com/user/SomeUser", Some("/user/SomeUser")),
    (
        "https://imgur.com/user/SomeUser/posts",
        Some("/user/SomeUser"),
    ),
    ("https://imgur.com/", None),
    ("https://imgur.com/upload", None),
    ("https://imgur.com/signin", None),
    ("https://imgur.com/search?q=frog", None),
    ("https://imgur.com/a/ab", None),
    ("https://imgur.com/a/title-short1", None),
    ("https://imgur.com/gallery/", None),
    ("https://imgur.com/r/aww/AbCd123", None),
    ("https://i.imgur.com/AbCd123.exe", None),
    ("https://i.imgur.com/AbCd123", None),
    ("https://i.imgur.com/a/AbCd123.jpg", None),
    ("https://i.stack.imgur.com/AbCd1.png", None),
];

const SAFETWITCH: Cases = &[
    ("https://www.twitch.tv/somechannel", Some("/somechannel")),
    (
        "https://m.twitch.tv/Some_Channel/videos",
        Some("/Some_Channel"),
    ),
    (
        "https://www.twitch.tv/videos/1234567890?t=1h2m3s",
        Some("/videos/1234567890"),
    ),
    (
        "https://www.twitch.tv/somechannel/v/1234567890",
        Some("/videos/1234567890"),
    ),
    (
        "https://www.twitch.tv/somechannel/clip/FunnyClipSlug-AbCd_123?filter=clips",
        Some("/somechannel/clip/FunnyClipSlug-AbCd_123"),
    ),
    (
        "https://clips.twitch.tv/FunnyClipSlug-AbCd_123",
        Some("/clip/FunnyClipSlug-AbCd_123"),
    ),
    ("https://www.twitch.tv/", None),
    ("https://www.twitch.tv/directory", None),
    ("https://www.twitch.tv/directory/game/Chess", None),
    ("https://www.twitch.tv/videos/abc", None),
    ("https://www.twitch.tv/settings/profile", None),
    ("https://www.twitch.tv/search?term=frog", None),
    ("https://www.twitch.tv/p/legal", None),
    ("https://www.twitch.tv/somechannel/unknown", None),
    ("https://clips.twitch.tv/embed?clip=FunnyClipSlug", None),
    ("https://clips.twitch.tv/a/b", None),
];

const LURK: Cases = &[
    ("https://www.twitch.tv/somechannel", Some("/somechannel")),
    // a live stream's page and nothing else
    ("https://www.twitch.tv/videos/1234567890", None),
    ("https://clips.twitch.tv/FunnyClipSlug-AbCd_123", None),
];

const BLUESKY: Cases = &[
    (
        "https://bsky.app/profile/someone.bsky.social/post/3labcdefgh2k",
        Some("/profile/someone.bsky.social/post/3labcdefgh2k"),
    ),
    (
        "https://bsky.app/profile/did:plc:abcdefghijklmnopqrstuvwx/post/3labcdefgh2k?ref_src=embed",
        Some("/profile/did:plc:abcdefghijklmnopqrstuvwx/post/3labcdefgh2k"),
    ),
    (
        "https://bsky.app/profile/example.org/",
        Some("/profile/example.org"),
    ),
    (
        "https://bsky.app/profile/did:web:example.org",
        Some("/profile/did:web:example.org"),
    ),
    (
        "https://bsky.app/search?q=%23frogs+from%3Asomeone.bsky.social",
        Some("/search?q=%23frogs+from%3Asomeone.bsky.social"),
    ),
    (
        "https://bsky.app/search?q=%D0%B6%D0%B0%D0%B1%D0%B0",
        Some("/search?q=%D0%B6%D0%B0%D0%B1%D0%B0"),
    ),
    ("https://bsky.app/", None),
    ("https://bsky.app/search", None),
    ("https://bsky.app/search?q=+", None),
    ("https://bsky.app/search?q=%3Cscript%3E", None),
    ("https://bsky.app/search?q=a&q=b", None),
    // a feed needs its author's did:, lists and starter packs have no page
    (
        "https://bsky.app/profile/someone.bsky.social/feed/whats-hot",
        None,
    ),
    (
        "https://bsky.app/profile/someone.bsky.social/lists/3labc",
        None,
    ),
    ("https://bsky.app/starter-pack/someone.example/3labc", None),
    (
        "https://bsky.app/profile/someone.bsky.social/post/3labc/liked-by",
        None,
    ),
    ("https://bsky.app/profile/someone", None),
    ("https://bsky.app/profile/-a.example", None),
    ("https://bsky.app/profile/did:plc:short", None),
    ("https://bsky.app/profile/did:key:abcdefghijkl", None),
    (
        "https://bsky.app/profile/did%3Aplc%3Aabcdefghijklmnopqrstuvwx",
        None,
    ),
    ("https://bsky.app/settings", None),
    ("https://bsky.social/profile/someone.bsky.social", None),
];

const THREADS: Cases = &[
    (
        "https://www.threads.net/@some.user_1/post/DAbc-1_xYz?xmt=AQGz",
        Some("/t/DAbc-1_xYz"),
    ),
    (
        "https://www.threads.com/@some.user_1/post/DAbc-1_xYz/",
        Some("/t/DAbc-1_xYz"),
    ),
    ("https://threads.net/t/DAbc-1_xYz/", Some("/t/DAbc-1_xYz")),
    // Shoelace answers a profile with a slash at the end with 404
    (
        "https://www.threads.net/@some.user_1/",
        Some("/@some.user_1"),
    ),
    (
        "https://threads.com/@some.user_1?igshid=a",
        Some("/@some.user_1"),
    ),
    ("https://www.threads.net/", None),
    ("https://www.threads.net/some.user_1", None),
    ("https://www.threads.net/@some.user_1/replies", None),
    ("https://www.threads.net/some.user_1/post/DAbc", None),
    ("https://www.threads.net/@some.user_1/post/", None),
    ("https://www.threads.net/@some.user_1/post/D%2FAbc", None),
    ("https://www.threads.net/search?q=frogs", None),
    ("https://threads.example/@some.user_1", None),
];

const PINTEREST: Cases = &[
    (
        "https://www.pinterest.com/pin/1234567890123456/",
        Some("/pin/1234567890123456"),
    ),
    // the app's share link: pinless has nothing behind the pin
    (
        "https://de.pinterest.com/pin/1234567890/sent/?invite_code=abc&sender=1&sfo=1",
        Some("/pin/1234567890"),
    ),
    (
        "https://www.pinterest.co.uk/pin/a-frog-on_a-log--1234567890/",
        Some("/pin/1234567890"),
    ),
    ("https://www.pinterest.de/some_user/", Some("/some_user/")),
    ("https://pinterest.com/some_user", Some("/some_user/")),
    (
        "https://www.pinterest.com/some_user/_saved/",
        Some("/some_user/_saved/"),
    ),
    (
        "https://www.pinterest.com/some_user/_created",
        Some("/some_user/_created/"),
    ),
    (
        "https://www.pinterest.com/some_user/frogs-and-toads/",
        Some("/some_user/frogs-and-toads"),
    ),
    (
        "https://www.pinterest.com/search/pins/?q=tree%20frogs&rs=typed",
        Some("/search/pins/?q=tree+frogs"),
    ),
    ("https://www.pinterest.com/", None),
    ("https://www.pinterest.com/pin/", None),
    ("https://www.pinterest.com/pin/abc/", None),
    ("https://www.pinterest.com/pin/a%2Fb--123/", None),
    ("https://www.pinterest.com/pin/1234567890/edit/", None),
    ("https://www.pinterest.com/search/pins/", None),
    ("https://www.pinterest.com/search/boards/?q=frogs", None),
    ("https://www.pinterest.com/ideas/frogs/123/", None),
    ("https://www.pinterest.com/today", None),
    ("https://www.pinterest.com/image", None),
    ("https://www.pinterest.com/some_user/_shop/", None),
    ("https://www.pinterest.com/some_user/board/section/", None),
    ("https://www.pinterest.com/some_user/fr%C3%B6sche/", None),
    // only Pinterest knows the pin
    ("https://pin.it/AbCd123", None),
    ("https://i.pinimg.com/originals/aa/bb/cc/a.jpg", None),
];

const SOUNDCLOUD: Cases = &[
    (
        "https://soundcloud.com/some-user/some-track_1?si=abc&utm_source=clipboard",
        Some("/some-user/some-track_1"),
    ),
    (
        "https://m.soundcloud.com/some-user/some-track?in=other/sets/mix#t=1:23",
        Some("/some-user/some-track"),
    ),
    ("https://soundcloud.com/some-user", Some("/some-user")),
    ("https://www.soundcloud.com/some-user/", Some("/some-user")),
    (
        "https://soundcloud.com/some-user/tracks",
        Some("/some-user"),
    ),
    (
        "https://soundcloud.com/some-user/sets",
        Some("/some-user/sets"),
    ),
    (
        "https://soundcloud.com/some-user/popular-tracks",
        Some("/some-user/popular-tracks"),
    ),
    (
        "https://soundcloud.com/some-user/sets/some-list?si=a",
        Some("/some-user/sets/some-list"),
    ),
    // soundcloak asks SoundCloud where the code leads
    (
        "https://on.soundcloud.com/AbCd123xYz",
        Some("/on/AbCd123xYz"),
    ),
    ("https://soundcloud.com/", None),
    ("https://soundcloud.com/discover", None),
    ("https://soundcloud.com/discover/sets/weekly", None),
    ("https://soundcloud.com/you/likes", None),
    ("https://soundcloud.com/search?q=frogs", None),
    ("https://soundcloud.com/tags/frogs", None),
    // a private track: its secret goes nowhere
    (
        "https://soundcloud.com/some-user/some-track/s-AbCd123",
        None,
    ),
    (
        "https://soundcloud.com/some-user/sets/some-list/s-AbCd1",
        None,
    ),
    (
        "https://soundcloud.com/some-user/some-track/recommended",
        None,
    ),
    ("https://soundcloud.com/some-user/comments", None),
    ("https://soundcloud.com/some%20user/a", None),
    ("https://on.soundcloud.com/", None),
    ("https://on.soundcloud.com/a/b", None),
    ("https://w.soundcloud.com/player/?url=a", None),
    ("https://api.soundcloud.com/tracks/1", None),
];

/// Every frontend with its table.
const TABLES: [(Frontend, Cases); 16] = [
    (Frontend::Kittygram, INSTAGRAM),
    (Frontend::Nitter, TWITTER),
    (Frontend::Teapawt, TWITTER),
    (Frontend::Teapot, TWITTER),
    (Frontend::Invidious, YOUTUBE),
    (Frontend::Piped, YOUTUBE),
    (Frontend::Redlib, REDDIT),
    (Frontend::Proxitok, PROXITOK),
    (Frontend::Tokai, TOKAI),
    (Frontend::Rimgo, IMGUR),
    (Frontend::Safetwitch, SAFETWITCH),
    (Frontend::Lurk, LURK),
    (Frontend::Skylib, BLUESKY),
    (Frontend::Shoelace, THREADS),
    (Frontend::Pinless, PINTEREST),
    (Frontend::Soundcloak, SOUNDCLOUD),
];

#[test]
fn every_frontend_serves_what_its_table_says() {
    assert_eq!(TABLES.map(|(frontend, _)| frontend), Frontend::ALL);
    for (frontend, cases) in TABLES {
        check(frontend, cases);
    }
}

#[test]
fn a_frontend_has_no_route_for_another_platforms_links() {
    for (frontend, _) in TABLES {
        for (other, cases) in TABLES {
            if other.platform() == frontend.platform() {
                continue;
            }
            for (source, _) in cases {
                assert_eq!(to(frontend, source), None, "{source} on {frontend:?}");
            }
        }
    }
}

#[test]
fn a_platform_is_recognised_whatever_frontend_is_configured() {
    for (frontend, cases) in TABLES {
        for (source, expected) in cases {
            let Some(content) = Url::parse(source).ok().and_then(|url| recognise(&url)) else {
                assert_eq!(*expected, None, "{source}");
                continue;
            };
            assert_eq!(content.platform(), frontend.platform(), "{source}");
        }
    }
}

#[test]
fn an_alternative_is_no_link_to_rewrite_again() {
    let base = Url::parse(BASE).unwrap();
    for (frontend, cases) in TABLES {
        for (_, expected) in cases {
            let Some(path) = expected else { continue };
            let target = Url::parse(&format!("{BASE}{path}")).unwrap();
            assert!(recognise(&target).is_none(), "{target}");
            for again in Frontend::ALL {
                assert!(
                    rewrite(&target, again, &base).is_none(),
                    "{target} on {frontend:?}"
                );
            }
        }
    }
}

#[test]
fn an_instance_keeps_its_scheme_and_port() {
    let base = Url::parse("http://redlib.lan:8080/").unwrap();
    let source = Url::parse("https://redd.it/1abcde?context=3").unwrap();
    assert_eq!(
        rewrite(&source, Frontend::Redlib, &base).unwrap().as_str(),
        "http://redlib.lan:8080/comments/1abcde"
    );
}

#[test]
fn an_instance_is_an_origin_of_a_frontend_of_its_platform() {
    let of = |frontend, url| Instance::new(Platform::Youtube, frontend, url);
    for url in [
        "https://yt.example.org",
        "https://yt.example.org/",
        "http://piped.lan:8080",
    ] {
        let instance = of(Frontend::Piped, url).unwrap();
        assert_eq!(
            instance.base.as_str().trim_end_matches('/'),
            url.trim_end_matches('/')
        );
    }
    for (frontend, url, says) in [
        (
            Frontend::Redlib,
            "https://yt.example.org",
            "frontend of reddit",
        ),
        (Frontend::Piped, "yt.example.org", "no URL"),
        (Frontend::Piped, "ftp://yt.example.org", "https://"),
        (
            Frontend::Piped,
            "https://user:pw@yt.example.org",
            "credentials",
        ),
        (Frontend::Piped, "https://yt.example.org/watch", "origin"),
        (Frontend::Piped, "https://yt.example.org/?a=b", "origin"),
        (Frontend::Piped, "https://yt.example.org/#a", "origin"),
        (
            Frontend::Piped,
            "https://www.youtube.com",
            "platform itself",
        ),
    ] {
        let error = format!("{:#}", of(frontend, url).unwrap_err());
        assert!(error.contains(says), "{url}\n→ {error}");
    }
}

#[test]
fn every_host_is_known_and_no_lookalike() {
    for host in [
        "www.instagram.com",
        "x.com",
        "youtu.be",
        "old.reddit.com",
        "vm.tiktok.com",
        "i.imgur.com",
        "clips.twitch.tv",
        "bsky.app",
        "www.threads.com",
        "de.pinterest.com",
        "on.soundcloud.com",
    ] {
        assert!(knows_host(host), "{host}");
    }
    for host in [
        "example.org",
        "instagram.com.evil.example",
        "xx.com",
        "t.co",
        "be",
        "pin.it",
        "someone.bsky.social",
    ] {
        assert!(!knows_host(host), "{host}");
    }
}

#[test]
fn times_are_read_as_seconds() {
    for (value, expected) in [
        ("90", Some(90)),
        ("90s", Some(90)),
        ("1m30s", Some(90)),
        ("1h2m3s", Some(3723)),
        ("2h", Some(7200)),
        ("1h30s", Some(3630)),
        ("", None),
        ("s", None),
        ("1m2h", None),
        ("1m1m", None),
        ("1x", None),
        ("-5", None),
        ("99999999999h", None),
        ("4294967295h", None),
    ] {
        assert_eq!(seconds(value), expected, "{value:?}");
    }
}

/// A small deterministic generator (xorshift): the same links on every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }
}

/// Whatever the link, an alternative is on the configured instance and made of plain
/// identifiers only (and a search's words, encoded): nothing of a hostile link is carried into
/// it.
#[test]
fn mangled_links_never_leave_the_instance() {
    const PIECES: [&str; 28] = [
        "/",
        "//",
        "..",
        "%2F",
        "%2e%2e",
        "?",
        "#",
        "&",
        "=",
        "@",
        ":",
        "\\",
        "<script>",
        "%00",
        " ",
        "\t",
        "evil.example",
        "https://evil.example/",
        "user:pw@",
        ":8080",
        "ä",
        "\u{202e}",
        "%",
        "'\"",
        "v=dQw4w9WgXcQ",
        "list=PL1",
        "t=1h",
        "p",
    ];
    let base = Url::parse(BASE).unwrap();
    let sources: Vec<&str> = TABLES
        .iter()
        .flat_map(|(_, cases)| cases.iter().map(|(source, _)| *source))
        .collect();
    let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
    let mut rewritten = 0;
    for _ in 0..40_000 {
        let mut link = sources[dice.roll(sources.len())].to_owned();
        for _ in 0..dice.roll(4) {
            let mut at = dice.roll(link.len() + 1);
            while !link.is_char_boundary(at) {
                at -= 1;
            }
            let piece = PIECES[dice.roll(PIECES.len())];
            match dice.roll(3) {
                0 => link.insert_str(at, piece),
                1 => link.truncate(at),
                _ => {
                    let rest: String = link[at..].chars().skip(1).collect();
                    link = format!("{}{piece}{rest}", &link[..at]);
                }
            }
        }
        let Ok(url) = Url::parse(&link) else { continue };
        for frontend in Frontend::ALL {
            let Some(target) = rewrite(&url, frontend, &base) else {
                continue;
            };
            rewritten += 1;
            assert_eq!(target.origin(), base.origin(), "{link}");
            assert!(
                target.username().is_empty() && target.fragment().is_none(),
                "{link}"
            );
            let plain = |text: &str| {
                text.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-@:".contains(c))
            };
            // Pinless has routes with a slash at the end
            let path = target.path().strip_suffix('/').unwrap_or(target.path());
            assert!(
                path.split('/').skip(1).all(|s| !s.is_empty() && plain(s)),
                "{link} → {target}"
            );
            assert!(
                target.query_pairs().all(|(key, value)| match &*key {
                    "q" => words(&value).as_deref() == Some(&*value),
                    _ => plain(&key) && plain(&value),
                }),
                "{link} → {target}"
            );
        }
    }
    // the generator does reach the adapters
    assert!(rewritten > 1000, "{rewritten}");
}
