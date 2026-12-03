#pragma once

#include "Runner.h"

#include <QJsonObject>
#include <optional>

namespace CustomRunner {

QString githubRepo(const QString& url);
// Canonical local folder path, or empty when the input is not an existing directory.
QString localDir(const QString& input);
// Local-folder equivalent of matchesVictory(): the VIctory workspace files exist.
bool matchesVictoryLocal(const QString& dir, bool* needsTables);
// The folder's own GitHub remote ("owner/name"): what a local runner's card
// names instead of a fake URL. Empty when the folder is no GitHub checkout.
QString gitHubRepo(const QString& dir);
// Shown on a fresh local runner until the user writes their own.
QString defaultLocalSummary();
// Longest description a local runner keeps; the edit fields cap input at it too.
inline constexpr int kLocalSummaryMaxLength = 140;
bool matchesVictory(const QJsonObject& tree, bool* needsTables);
// The pre-cache command the fork defines in apps/victory/src/main.rs at the pinned commit: "warm"
// (warm <paths>), "translate" (translate --cache --pipelines <paths>), or empty when the source shows
// neither, so a fork that cannot pre-cache is never offered one it does not implement.
QString precacheContract(const QByteArray& mainRs);
// "play" when the CLI defines a Play command, else "run".
QString launchCommand(const QByteArray& mainRs);
// The launch/pre-cache contract a local folder's own source declares right now. nullopt when
// apps/victory/src/main.rs cannot be read; callers then keep the imported values.
struct LocalContract {
    bool play = false;
    bool getD3d12 = false; // the fork defines its own `get-d3d12` command
    QString precache; // "warm", "translate", or empty when the source defines neither
};
// The Cargo package and binary a local fork actually builds; forks such as Whiplash keep the
// victory package but rename its [[bin]], so a hardcoded --bin victory cannot compile them.
struct LocalBuild {
    QString package;
    QString binary;
};
LocalBuild readLocalBuild(const QString& dir);
std::optional<LocalContract> readLocalContract(const QString& dir);
// source with its play/precache refreshed from the folder being built and its needsTables
// rechecked against the files there now, so a rebuild fetches the tables only when they are
// actually missing instead of replacing a file the user placed themselves; the import-time
// values when the folder cannot be read.
QJsonObject resolveLocalSource(const QString& dir, const QJsonObject& source);
std::optional<RunnerSpec> victory(const QString& repo, const QJsonObject& source);
// Local-folder runner: builds the checkout in place with the same steps, without cloning.
std::optional<RunnerSpec> victoryLocal(const QString& name, const QString& dir, const QJsonObject& source);
bool isWindowsExecutable(const QString& path);

}
