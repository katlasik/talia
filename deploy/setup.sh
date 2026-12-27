#!/usr/bin/env bash
# Prepares one Google Cloud project for talia. Run it once per environment, as the project's owner:
#
#   PROJECT_ID=my-project deploy/setup.sh
#
# The project must exist and have billing. Running it again is safe: it creates only what is missing.
set -euo pipefail

PROJECT_ID=${PROJECT_ID:?set PROJECT_ID}
GITHUB_REPO=${GITHUB_REPO:-katlasik/talia}
REGION=europe-central2
SERVICE=talia-api
POOL=github
PROVIDER=talia

export CLOUDSDK_CORE_PROJECT=$PROJECT_ID
export CLOUDSDK_CORE_DISABLE_PROMPTS=1

for tool in gcloud curl openssl; do
  if ! command -v "$tool" >/dev/null; then
    echo "Install $tool first." >&2
    exit 1
  fi
done
if ! gcloud firestore backups schedules create --help >/dev/null 2>&1; then
  echo "This gcloud is too old. Run: gcloud components update" >&2
  exit 1
fi

number=$(gcloud projects describe "$PROJECT_ID" --format='value(projectNumber)')
echo "Project:  $PROJECT_ID ($number)"
echo "Account:  $(gcloud config get-value account 2>/dev/null)"
echo "Region:   $REGION (Firestore's location cannot be changed later)"
echo "Deploys:  main branch of github.com/$GITHUB_REPO"
read -r -p "Type the project ID to continue: " answer
if [[ $answer != "$PROJECT_ID" ]]; then
  echo "Stopped, nothing changed."
  exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

step() { printf '\n== %s\n' "$*"; }
exists() { "$@" >/dev/null 2>&1; }

# Things just created take a moment to be visible everywhere.
retry() {
  local try
  for try in 1 2 3 4 5 6; do
    if "$@" >/dev/null; then return; fi
    echo "Not ready yet, trying again ($try of 6)..."
    sleep 10
  done
  return 1
}

# google <method> <url> [json]: calls a Google API as the signed-in user. The token stays out of the process list.
google() {
  gcloud auth print-access-token | sed 's/^/Authorization: Bearer /' |
    curl -sS --fail -X "$1" -H @- -H "x-goog-user-project: $PROJECT_ID" -H 'Content-Type: application/json' \
      ${3:+-d "$3"} "$2"
}

step "Services"
gcloud services enable \
  artifactregistry.googleapis.com cloudresourcemanager.googleapis.com cloudscheduler.googleapis.com \
  firebase.googleapis.com firebasehosting.googleapis.com firebaserules.googleapis.com firestore.googleapis.com \
  iam.googleapis.com iamcredentials.googleapis.com run.googleapis.com secretmanager.googleapis.com \
  serviceusage.googleapis.com sts.googleapis.com

step "Firebase"
firebase=https://firebase.googleapis.com/v1beta1/projects/$PROJECT_ID
sites=https://firebasehosting.googleapis.com/v1beta1/projects/$PROJECT_ID/sites
if ! exists google GET "$firebase"; then
  if ! retry google POST "$firebase:addFirebase" '{}'; then
    echo "Could not add Firebase. If this account has never used it, accept the terms at" >&2
    echo "https://console.firebase.google.com (start creating a project there), then run this again." >&2
    exit 1
  fi
fi
retry google GET "$firebase"
if ! exists google GET "$sites/$PROJECT_ID"; then
  retry google POST "$sites?siteId=$PROJECT_ID" '{}'
fi

step "Firestore"
if ! exists gcloud firestore databases describe --database='(default)'; then
  gcloud firestore databases create --database='(default)' --location="$REGION" \
    --type=firestore-native --edition=standard --delete-protection
fi
place=$(gcloud firestore databases describe --database='(default)' --format='value(locationId)')
if [[ $place != "$REGION" ]]; then
  echo "The existing database is in $place, not $REGION." >&2
  exit 1
fi
schedules=$(gcloud firestore backups schedules list --database='(default)' --format='value(name)')
if [[ -z $schedules ]]; then
  gcloud firestore backups schedules create --database='(default)' --recurrence=daily --retention=7d
fi

step "Image repository"
if ! exists gcloud artifacts repositories describe talia --location="$REGION"; then
  gcloud artifacts repositories create talia --location="$REGION" --repository-format=docker
fi
cat >"$work/cleanup.json" <<'JSON'
[
  { "name": "keep-newest", "action": { "type": "Keep" }, "mostRecentVersions": { "keepCount": 3 } },
  { "name": "delete-older", "action": { "type": "Delete" }, "condition": { "tagState": "any", "olderThan": "1d" } }
]
JSON
gcloud artifacts repositories set-cleanup-policies talia --location="$REGION" --policy="$work/cleanup.json" --no-dry-run

step "Secrets"
for secret in ADMIN_PASSWORD WORKER_TOKEN; do
  if ! exists gcloud secrets describe "$secret"; then
    gcloud secrets create "$secret" --replication-policy=user-managed --locations="$REGION"
  fi
  if ! exists gcloud secrets versions describe latest --secret="$secret"; then
    openssl rand -hex 24 | tr -d '\n' | gcloud secrets versions add "$secret" --data-file=-
  fi
done

step "Service accounts"
api=$SERVICE@$PROJECT_ID.iam.gserviceaccount.com
deployer=talia-deploy@$PROJECT_ID.iam.gserviceaccount.com
for account in "$SERVICE" talia-deploy; do
  if ! exists gcloud iam service-accounts describe "$account@$PROJECT_ID.iam.gserviceaccount.com"; then
    gcloud iam service-accounts create "$account"
  fi
done

# grant <account> <role>
grant() {
  retry gcloud projects add-iam-policy-binding "$PROJECT_ID" --member="serviceAccount:$1" --role="roles/$2" --condition=None
}
grant "$api" datastore.user
for secret in ADMIN_PASSWORD WORKER_TOKEN; do
  retry gcloud secrets add-iam-policy-binding "$secret" \
    --member="serviceAccount:$api" --role=roles/secretmanager.secretAccessor
done
for role in run.developer artifactregistry.writer firebasehosting.admin firebaserules.admin datastore.indexAdmin \
  serviceusage.serviceUsageConsumer serviceusage.apiKeysViewer; do
  grant "$deployer" "$role"
done
retry gcloud iam service-accounts add-iam-policy-binding "$api" \
  --member="serviceAccount:$deployer" --role=roles/iam.serviceAccountUser

step "Sign-in from GitHub"
if ! exists gcloud iam workload-identity-pools describe "$POOL" --location=global; then
  gcloud iam workload-identity-pools create "$POOL" --location=global
fi
if ! exists gcloud iam workload-identity-pools providers describe "$PROVIDER" \
  --location=global --workload-identity-pool="$POOL"; then
  gcloud iam workload-identity-pools providers create-oidc "$PROVIDER" \
    --location=global --workload-identity-pool="$POOL" \
    --issuer-uri=https://token.actions.githubusercontent.com \
    --attribute-mapping='google.subject=assertion.sub,attribute.repository=assertion.repository' \
    --attribute-condition="assertion.repository == '$GITHUB_REPO' && assertion.ref == 'refs/heads/main'"
fi
pool=projects/$number/locations/global/workloadIdentityPools/$POOL
retry gcloud iam service-accounts add-iam-policy-binding "$deployer" --role=roles/iam.workloadIdentityUser \
  --member="principalSet://iam.googleapis.com/$pool/attribute.repository/$GITHUB_REPO"

step "Cloud Run"
# A sample image until the first deploy. Public, because Firebase Hosting has to reach it; the API checks access itself.
if ! exists gcloud run services describe "$SERVICE" --region="$REGION"; then
  gcloud run deploy "$SERVICE" --region="$REGION" --image=us-docker.pkg.dev/cloudrun/container/hello \
    --service-account="$api" --allow-unauthenticated \
    --min-instances=0 --max-instances=1 --cpu=1 --memory=512Mi --cpu-throttling --timeout=60
fi

step "Scheduler"
url=$(gcloud run services describe "$SERVICE" --region="$REGION" --format='value(status.url)')
verb=create
headers=--headers
if exists gcloud scheduler jobs describe send-due --location="$REGION"; then
  verb=update
  headers=--update-headers
fi
# In a private file, so that the token does not show up in the process list or gcloud's logs.
{
  printf '%s:\n  Authorization: "Bearer ' "$headers"
  gcloud secrets versions access latest --secret=WORKER_TOKEN
  printf '"\n'
} >"$work/headers.yaml"
# Only the name is printed, because the full answer contains the token.
gcloud scheduler jobs "$verb" http send-due --location="$REGION" --schedule='* * * * *' \
  --uri="$url/api/internal/send-due" --http-method=POST --attempt-deadline=60s \
  --flags-file="$work/headers.yaml" --format='value(name)'

cat <<DONE

Done. Set these GitHub variables (Settings > Secrets and variables > Actions > Variables).
They are not secrets. The names are for the test environment:

  TEST_GCP_PROJECT_ID=$PROJECT_ID
  TEST_WIF_PROVIDER=$pool/providers/$PROVIDER
  TEST_DEPLOY_SA=$deployer

To see the panel password:
  gcloud secrets versions access latest --secret=ADMIN_PASSWORD --project=$PROJECT_ID

Also set a budget alert: https://console.cloud.google.com/billing/budgets
DONE
