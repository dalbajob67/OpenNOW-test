//! Game library through the GFN GraphQL catalog.
//!
//! Query shape and the `vpcId` lookup follow `native/opennow-core/src/gfn/catalog.rs`
//! (`library_catalog`). Cover art is downloaded as raw bytes; the minimal UI
//! draws the title text, so no image decoder is linked in.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use super::{GfnClient, GRAPHQL_URL, User};

const LIBRARY_QUERY: &str = r#"query GetLibraryApps(
  $vpcId: String!, $locale: String!, $sortString: String!,
  $fetchCount: Int!, $cursor: String!, $filters: AppFilterFields!
) {
  apps(vpcId: $vpcId, language: $locale, orderBy: $sortString, first: $fetchCount, after: $cursor, filters: $filters) {
    numberReturned numberSupported pageInfo { hasNextPage endCursor totalCount }
    items {
      id title developerName publisherName genres supportedControls
      library { favorited }
      images { KEY_ART KEY_IMAGE GAME_BOX_ART TV_BANNER HERO_IMAGE MARQUEE_HERO_IMAGE FEATURE_IMAGE GAME_LOGO SCREENSHOTS }
      variants {
        id appStore storeUrl supportedControls paymentModels { __typename } subscriptions
        gfn {
          status
          features {
            __typename
            ... on GfnSubscriptionFeatureValue { key value }
            ... on GfnSubscriptionFeatureValueList { key values }
          }
          library { status selected lastPlayedDate playStatus installed subscription }
          stateDetails { __typename ... on VariantGfnAutoPatchingMetadata { subType startTime endTime historicalEtaMins etaPredictionType } ... on VariantGfnManualPatchingMetadata { subType startTime endTime } ... on VariantGfnMaintenanceMetadata { subType } }
        }
      }
      gfn { playType playabilityState minimumMembershipTierLabel catalogSkuStrings { SKU_BASED_TAG SKU_BASED_PLAYABILITY_TEXT } }
      itemMetadata { campaignIds }
    }
  }
}"#;

#[derive(Debug, Clone)]
pub struct Game {
    pub app_id: String,
    pub title: String,
    pub publisher: String,
    pub image_url: Option<String>,
    /// Selected/owned variant, retained for diagnostics.
    pub variant_id: Option<String>,
    /// Numeric variant id accepted by CloudMatch, with the catalog id as fallback.
    pub launch_id: String,
    pub last_played: Option<String>,
}

impl GfnClient {
    /// `vpcId` comes from `{provider streaming base}v2/serverInfo`
    /// (`requestStatus.serverId`), cached for the session.
    pub fn vpc_id(&mut self) -> Result<String> {
        self.refresh_if_needed()
            .context("could not renew the GFN session before catalog access")?;
        if let Some(vpc) = self.vpc_id.clone() {
            return Ok(vpc);
        }
        let base = self.provider.streaming_base()?;
        let url = format!("{base}v2/serverInfo");
        let response = self
            .http
            .get(&url)
            .headers(self.native_headers()?)
            .send()
            .context("server info request failed")?;
        if !response.status().is_success() {
            bail!("server info failed with HTTP {}", response.status());
        }
        let payload = response.json::<Value>()?;
        let vpc = verified_vpc(&payload)?;
        self.vpc_id = Some(vpc.clone());
        Ok(vpc)
    }

    /// Fetches one bounded library page. `cursor` is empty for the first page.
    pub fn library_page(&mut self, cursor: &str, count: u32) -> Result<(Vec<Game>, Option<String>)> {
        let vpc = self.vpc_id()?;
        let variables = json!({
            "vpcId": vpc,
            "locale": "en_US",
            "sortString": "variants.gfn.library.lastPlayedDate:DESC,computedValues.libraryAddedDate:DESC,sortName:ASC",
            "fetchCount": count,
            "cursor": cursor,
            "filters": {"variants": {"gfn": {"library": {"status": {"notEquals": "NOT_OWNED"}}}}}
        });
        let response = self
            .http
            .post(GRAPHQL_URL)
            .headers(self.graphql_headers()?)
            .json(&json!({"query": LIBRARY_QUERY, "variables": variables}))
            .send()
            .context("library query failed")?;
        if !response.status().is_success() {
            bail!("library query failed with HTTP {}", response.status());
        }
        let payload = response.json::<Value>()?;
        if let Some(errors) = payload["errors"].as_array() {
            if !errors.is_empty() {
                bail!("library query returned GraphQL errors: {errors:?}");
            }
        }
        let apps = &payload["data"]["apps"];
        if !apps.is_object() {
            bail!("library response has no apps field");
        }
        let items = apps["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let games = items.iter().filter_map(game_from_item).collect();
        let next_cursor = apps["pageInfo"]["endCursor"]
            .as_str()
            .filter(|value| !value.is_empty() && apps["pageInfo"]["hasNextPage"] == true)
            .map(str::to_owned);
        Ok((games, next_cursor))
    }

    /// Convenience wrapper that fetches the first page.
    pub fn library(&mut self) -> Result<Vec<Game>> {
        Ok(self.library_page("", 64)?.0)
    }

    /// Downloads cover art. Kept as raw bytes so the UI can grow an image
    /// decoder without touching the catalog layer.
    pub fn download_cover(&self, url: &str) -> Result<Vec<u8>> {
        let response = self
            .http
            .get(url)
            .header(reqwest::header::USER_AGENT, super::NATIVE_USER_AGENT)
            .send()
            .context("cover download failed")?;
        if !response.status().is_success() {
            bail!("cover download failed with HTTP {}", response.status());
        }
        Ok(response.bytes()?.to_vec())
    }
}

/// Verifies the provider's VPC selection using the same acceptance rules as
/// the desktop core. A missing status is tolerated for older serverInfo
/// responses; when present, numeric strings are accepted as well as numbers.
fn verified_vpc(payload: &Value) -> Result<String> {
    let status = &payload["requestStatus"];
    if status.get("statusCode").is_some() && number_value(&status["statusCode"]) != Some(1.0) {
        bail!("provider server info reported an unsuccessful status");
    }
    status["serverId"]
        .as_str()
        .filter(|value| !value.trim().is_empty() && value.len() <= 256)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("provider server info did not include a verified VPC"))
}

fn number_value(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

fn game_from_item(item: &Value) -> Option<Game> {
    let app_id = item["id"].as_str()?.to_owned();
    let title = item["title"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or("Unknown title")
        .to_owned();
    let publisher = item["publisherName"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or("Unknown publisher")
        .to_owned();
    let image_url = item["images"].as_object().and_then(pick_image);
    let variants = item["variants"].as_array()?;
    let selected = variants
        .iter()
        .position(|variant| variant["gfn"]["library"]["selected"] == true);
    let in_library = variants.iter().position(|variant| {
        matches!(
            variant["gfn"]["library"]["status"].as_str(),
            Some("MANUAL" | "PLATFORM_SYNC" | "IN_LIBRARY")
        )
    });
    let variant = selected
        .or(in_library)
        .and_then(|index| variants.get(index))
        .or_else(|| variants.first())?;
    let variant_id = variant["id"].as_str().map(str::to_owned);
    let numeric_variant = variants.iter().find_map(|variant| {
        variant["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .map(str::to_owned)
    });
    let launch_id = variant_id
        .as_deref()
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned)
        .or(numeric_variant)
        .or_else(|| {
            (!app_id.is_empty() && app_id.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| app_id.clone())
        })?;
    let last_played = variant["gfn"]["library"]["lastPlayedDate"]
        .as_str()
        .map(str::to_owned);
    Some(Game {
        app_id,
        title,
        publisher,
        image_url,
        variant_id,
        launch_id,
        last_played,
    })
}

/// Picks the best available artwork key. NVIDIA image URLs are rewritten to a
/// bounded size by the desktop core; the Vita client keeps the server default
/// and relies on the title text fallback when no key is present.
fn pick_image(images: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["GAME_BOX_ART", "KEY_IMAGE", "KEY_ART", "HERO_IMAGE", "TV_BANNER"] {
        if let Some(url) = images.get(key).and_then(Value::as_str) {
            if !url.trim().is_empty() {
                return Some(url.to_owned());
            }
        }
    }
    None
}

/// Kept so the profile type stays in the module's public surface for future
/// account screens.
pub type CatalogUser = User;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpc_verification_accepts_native_numeric_status_forms() {
        for status in [json!(1), json!("1"), json!(" 1.0 ")] {
            let payload = json!({"requestStatus":{"statusCode":status,"serverId":" vpc-1 "}});
            assert_eq!(verified_vpc(&payload).unwrap(), " vpc-1 ");
        }
        // The desktop accepts legacy responses which omit statusCode.
        assert_eq!(
            verified_vpc(&json!({"requestStatus":{"serverId":"vpc-1"}})).unwrap(),
            "vpc-1"
        );
    }

    #[test]
    fn vpc_verification_rejects_bad_status_and_unbounded_ids() {
        for status in [json!(0), json!(2), json!("no"), json!(null)] {
            let payload = json!({"requestStatus":{"statusCode":status,"serverId":"vpc-1"}});
            assert!(verified_vpc(&payload).is_err());
        }
        for server_id in ["", "   "] {
            let payload = json!({"requestStatus":{"serverId":server_id}});
            assert!(verified_vpc(&payload).is_err());
        }
        let too_long = "x".repeat(257);
        assert!(verified_vpc(&json!({"requestStatus":{"serverId":too_long}})).is_err());
        let maximum = "x".repeat(256);
        assert!(verified_vpc(&json!({"requestStatus":{"serverId":maximum}})).is_ok());
    }
}
