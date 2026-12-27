use matrix_sdk::ruma::{room_id, user_id, RoomId, UserId};
use serde_json::json;
use wiremock::{matchers::method, Mock, ResponseTemplate};

use super::Standing;
use crate::{
    testing::{events, sdk_test::JoinedRoomBuilder, security, Homeserver, Members},
    Bot,
};

fn chat() -> &'static RoomId {
    room_id!("!chat:example.org")
}

fn house() -> &'static RoomId {
    room_id!("!house:example.org")
}

fn floor() -> &'static RoomId {
    room_id!("!floor:example.org")
}

fn alice() -> &'static UserId {
    user_id!("@alice:example.org")
}

/// A bot whose members are those of the house and of a floor, in both, and in a room with Alice.
struct Bench {
    homeserver: Homeserver,
    bot: Bot,
    house: Members,
    floor: Members,
    _dir: tempfile::TempDir,
}

impl Bench {
    async fn new() -> Self {
        let homeserver = Homeserver::new().await;
        let dir = tempfile::tempdir().unwrap();
        let rooms = format!("dm_rooms = [\"{}\", \"{}\"]", house(), floor());
        let bot = homeserver
            .start_bot(dir.path(), &security(&rooms))
            .await
            .unwrap();
        for room in [house(), floor(), chat()] {
            homeserver.join(&bot, room).await;
        }
        let (house, floor) = (
            homeserver.members(house()).await,
            homeserver.members(floor()).await,
        );
        Self {
            homeserver,
            bot,
            house,
            floor,
            _dir: dir,
        }
    }

    /// The room is the bot's direct chat with Alice.
    async fn private() -> Self {
        let bench = Self::new().await;
        bench.homeserver.private_state(chat(), alice()).await;
        bench.homeserver.direct(&bench.bot, chat(), alice()).await;
        bench
    }

    async fn standing(&self, user: &UserId) -> Standing {
        let room = self.bot.client.get_room(chat()).unwrap();
        self.bot.standing(&room, user).await
    }
}

#[tokio::test]
async fn a_member_of_any_of_the_rooms_until_they_leave() {
    let bench = Bench::private().await;
    assert_eq!(bench.standing(alice()).await, Standing::Stranger);
    bench.floor.set(alice(), true);
    assert_eq!(bench.standing(alice()).await, Standing::Member);
    // one of the rooms cannot be asked: the other still answers for her, not against her
    bench.house.away(true);
    assert_eq!(bench.standing(alice()).await, Standing::Member);
    bench.floor.set(alice(), false);
    assert_eq!(bench.standing(alice()).await, Standing::Unknown);
    bench.house.away(false);
    assert_eq!(bench.standing(alice()).await, Standing::Stranger, "at once");
}

#[tokio::test]
async fn a_group_of_two_is_no_private_chat() {
    let bench = Bench::new().await;
    bench.house.set(alice(), true);
    // just the two of them, encrypted and closed: still a group, the bot's m.direct has none
    bench.homeserver.private_state(chat(), alice()).await;
    let direct = |body, status| {
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex("/account_data/m.direct$"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .up_to_n_times(1)
            .with_priority(1)
    };
    let server = bench.homeserver.server().server();
    for (body, status, standing) in [
        (
            json!({"errcode": "M_NOT_FOUND", "error": "none"}),
            404,
            Standing::NotPrivate,
        ),
        (
            json!({alice(): ["!another:example.org"]}),
            200,
            Standing::NotPrivate,
        ),
        (
            json!({alice(): [chat()], "@bob:example.org": [chat()]}),
            200,
            Standing::NotPrivate,
        ),
        (
            json!({"errcode": "M_FORBIDDEN", "error": "no"}),
            403,
            Standing::Unknown,
        ),
        // the join wrote it, the sync did not bring it yet
        (json!({alice(): [chat()]}), 200, Standing::Member),
    ] {
        direct(body.clone(), status).mount(server).await;
        assert_eq!(bench.standing(alice()).await, standing, "{body}");
    }
    // somebody else's direct chat
    bench
        .homeserver
        .direct(&bench.bot, chat(), user_id!("@bob:example.org"))
        .await;
    assert_eq!(bench.standing(alice()).await, Standing::NotPrivate);
}

#[tokio::test]
async fn a_third_person_ends_it() {
    let bench = Bench::private().await;
    bench.house.set(alice(), true);
    assert_eq!(bench.standing(alice()).await, Standing::Member);
    let bob = user_id!("@bob:example.org");
    let invited = events(chat(), alice())
        .member(alice())
        .invited(bob)
        .into_raw_sync_state();
    bench
        .homeserver
        .server()
        .sync_room(
            &bench.bot.client,
            JoinedRoomBuilder::new(chat()).add_state_event(invited),
        )
        .await;
    assert_eq!(
        bench.standing(alice()).await,
        Standing::NotPrivate,
        "invited is enough"
    );
}

#[tokio::test]
async fn no_word_about_the_chat_is_no_yes() {
    let bench = Bench::new().await;
    bench.house.set(alice(), true);
    bench
        .homeserver
        .private_state(chat(), alice())
        .await
        .set(true);
    bench.homeserver.direct(&bench.bot, chat(), alice()).await;
    assert_eq!(bench.standing(alice()).await, Standing::Unknown);
}
