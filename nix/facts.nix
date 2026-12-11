# Configuration extractor.
#
# Reads an evaluated NixOS configuration and returns the static facts the
# generator needs, as a plain attribute set that serializes to JSON
# (schema nixamura.closure/v1).
#
# Three rules keep this honest:
#
#  * All or nothing. Every setting is either carried into the image, covered
#    by an assumption the author has acknowledged in `nixamura.assume`, or an
#    evaluation error. There is no fallback and no silent drop. All problems
#    are collected and reported together.
#
#  * Source only. The package set must be evaluated with
#    `allowNonSource = false`, so nothing in the closure is a prebuilt binary.
#
#  * String context is the closure. Values under `services` keep their Nix
#    string context, so the store paths they mention become the image's
#    contents. Values under `notCarried` have their context discarded: they are
#    recorded, but pull nothing into the image.
{
  lib,
  config,
  pkgs,
}:
let
  inherit (lib)
    attrNames
    concatStringsSep
    elem
    filterAttrs
    hasPrefix
    mapAttrs
    subtractLists
    optional
    optionals
    concatMap
    unique
    ;
  cfg = config.nixamura;
  strip = builtins.unsafeDiscardStringContext;
  stripDeep =
    v:
    if builtins.isString v then
      strip v
    else if builtins.isList v then
      map stripDeep v
    else if builtins.isAttrs v then
      mapAttrs (_: stripDeep) v
    else
      v;

  # serviceConfig keys the generator compiles into the residual init.
  carriedKeys = [
    "ExecStart"
    "ExecStartPre"
    "Type"
    "NotifyAccess"
    "User"
    "Group"
    "SupplementaryGroups"
    "Restart"
    "RestartSec"
    "SuccessExitStatus"
    "RestartPreventExitStatus"
    "UMask"
    "WorkingDirectory"
    "Environment"
    "EnvironmentFile"
    "AmbientCapabilities"
    "CapabilityBoundingSet"
    "NoNewPrivileges"
  ]
  ++ concatMap
    (d: [
      "${d}Directory"
      "${d}DirectoryMode"
    ])
    [
      "Runtime"
      "State"
      "Cache"
      "Logs"
      "Configuration"
    ];
  isCarriedKey = k: elem k carriedKeys || hasPrefix "Limit" k;

  # Sandboxing settings. They only restrict what a service may do; a service
  # that stays inside its sandbox behaves the same without it. Not enforced,
  # so the author must acknowledge service/<name>/sandboxing.
  isSandboxKey =
    k:
    hasPrefix "Protect" k
    || hasPrefix "Private" k
    || hasPrefix "Restrict" k
    || hasPrefix "IPAddress" k
    || hasPrefix "Device" k
    || elem k [
      "SystemCallFilter"
      "SystemCallArchitectures"
      "SystemCallErrorNumber"
      "LockPersonality"
      "MemoryDenyWriteExecute"
      "RemoveIPC"
      "ProcSubset"
      "ReadWritePaths"
      "ReadOnlyPaths"
      "InaccessiblePaths"
      "NoExecPaths"
      "ExecPaths"
      "KeyringMode"
    ];

  # Reload hooks: meaningless when configuration cannot change after the build.
  isReloadKey = k: elem k [ "ExecReload" ];

  # How systemd stops a service. Nothing stops services in the image; when a
  # main process exits, any processes it left behind keep running.
  isStopKey =
    k:
    hasPrefix "Kill" k
    || hasPrefix "ExecStop" k
    || elem k [
      "TimeoutSec"
      "TimeoutStartSec"
      "TimeoutStopSec"
      "FinalKillSignal"
      "SendSIGKILL"
      "SendSIGHUP"
    ];

  # Units outside the appliance that a service may refer to. Each is satisfied
  # by construction: the residual init mounts filesystems and the kernel
  # configures the network before any service starts, and nothing shuts down.
  satisfiedUnits = [
    "basic.target"
    "local-fs.target"
    "multi-user.target"
    "network.target"
    "network-online.target"
    "nss-lookup.target"
    "shutdown.target"
    "sysinit.target"
    "system.slice"
    "systemd-journald.socket"
    "-.mount"
  ];

  unitConfigKeys = [
    "Description"
    "Documentation"
    "After"
    "Before"
    "Wants"
    "Requires"
    "Conflicts"
  ];

  # NixOS adds these to every unit. They point into the general-purpose
  # system profile, which the image does not contain (locale-and-time-zone).
  profileEnv = [
    "LOCALE_ARCHIVE"
    "TZDIR"
  ];

  # Commands the generator can compile: no systemd prefixes, specifiers,
  # variable expansion or command separators.
  plainCommand = c: builtins.isString c && builtins.match "/[^$%;\\\\]*" c != null;

  applianceUnits = map (n: "${n}.service") cfg.services;
  known = u: elem u applianceUnits || elem u satisfiedUnits;

  service =
    name:
    let
      exists = config.systemd.services ? ${name};
      unit = config.systemd.services.${name};
      sc = unit.serviceConfig;
      p = msg: "service '${name}': ${msg}";
      list = v: if builtins.isList v then v else [ v ];

      user = sc.User or "root";
      userCfg = config.users.users.${user} or null;
      group = sc.Group or (if userCfg == null then "root" else userCfg.group);
      groupCfg = config.users.groups.${group} or null;
      extraGroupNames = unique (
        (if userCfg == null then [ ] else userCfg.extraGroups)
        ++ attrNames (filterAttrs (_: g: elem user g.members) config.users.groups)
        ++ concatMap (lib.splitString " ") (list (sc.SupplementaryGroups or [ ]))
      );
      extraGroups = map (g: {
        name = g;
        gid = config.users.groups.${g}.gid or null;
      }) (builtins.filter (g: g != group && g != "") extraGroupNames);

      type = sc.Type or "simple";
      dependents = builtins.filter (
        other:
        other != name
        && elem "${name}.service" (
          config.systemd.services.${other}.after or [ ]
        )
      ) cfg.services;
      commands = list (sc.ExecStart or [ ]) ++ list (sc.ExecStartPre or [ ]);
      unknownKeys = builtins.filter (
        k: !(isCarriedKey k || isSandboxKey k || isReloadKey k || isStopKey k)
      ) (attrNames sc);
      unknownUnitKeys = builtins.filter (
        k: !(elem k unitConfigKeys || hasPrefix "StartLimit" k || hasPrefix "X-" k)
      ) (attrNames unit.unitConfig);
      refs = what: v: optional (builtins.filter (u: !(known u)) v != [ ]) (
        p "${what} units outside the appliance: ${concatStringsSep ", " (builtins.filter (u: !(known u)) v)}"
      );
      empty =
        what: v: optional (v != [ ]) (p "${what} = [ ${concatStringsSep " " v} ] is not supported");

      problems =
        optional (unknownKeys != [ ]) (p "unsupported serviceConfig keys: ${concatStringsSep ", " unknownKeys}")
        ++ optional (unknownUnitKeys != [ ]) (
          p "unsupported unitConfig keys: ${concatStringsSep ", " unknownUnitKeys}"
        )
        ++ optional (!(elem type [
          "simple"
          "exec"
          "notify"
        ])) (p "Type=${type} is not supported")
        ++ optional (type == "notify" && dependents != [ ]) (
          p "Type=notify with services ordered after it (${concatStringsSep ", " dependents}) is not supported"
        )
        ++ optional (!(elem (sc.Restart or "no") [
          "no"
          "always"
          "on-failure"
        ])) (p "Restart=${sc.Restart} is not supported")
        ++ optional (builtins.length (list (sc.ExecStart or [ ])) != 1) (p "exactly one ExecStart is required")
        ++ map (c: p "command uses systemd expansion or prefixes: ${toString c}") (
          builtins.filter (c: !(plainCommand c)) commands
        )
        ++ refs "ordered after" unit.after
        ++ refs "ordered before" unit.before
        ++ refs "wants" unit.wants
        ++ refs "requires" unit.requires
        ++ refs "conflicts with" unit.conflicts
        ++ empty "bindsTo" unit.bindsTo
        ++ empty "partOf" unit.partOf
        ++ empty "onFailure" unit.onFailure
        ++ empty "startAt" (list unit.startAt)
        ++ optional (userCfg == null) (p "User=${user} is not declared in users.users")
        ++ optional (userCfg != null && userCfg.uid == null) (
          p "user '${user}' has no static uid; set users.users.${user}.uid"
        )
        ++ optional (groupCfg == null) (p "Group=${group} is not declared in users.groups")
        ++ optional (groupCfg != null && groupCfg.gid == null) (
          p "group '${group}' has no static gid; set users.groups.${group}.gid"
        )
        ++ map (g: p "supplementary group '${g.name}' has no static gid") (
          builtins.filter (g: g.gid == null) extraGroups
        );

      sandboxing = filterAttrs (k: _: isSandboxKey k) sc;
      reload = filterAttrs (k: _: isReloadKey k) sc;
      stop = filterAttrs (k: _: isStopKey k) sc;
      startLimit = filterAttrs (k: _: hasPrefix "StartLimit" k) unit.unitConfig;
      a = suffix: statement: detail: {
        id = "service/${name}/${suffix}";
        statement = "${name} ${statement}: ${concatStringsSep ", " (attrNames detail)}.";
        source = "systemd.services.${name}";
        guard = "none: the settings are not enforced";
      };
    in
    if !exists then
      {
        problems = [ "no such systemd service '${name}'" ];
        assumptions = [ ];
        carried = null;
      }
    else
      {
        inherit problems;
        assumptions =
          optional (sandboxing != { }) (a "sandboxing" "behaves the same without its systemd sandboxing" sandboxing)
          ++ optional (reload != { }) (a "reload" "is never reloaded" reload)
          ++ optional (stop != { }) (
            a "stop" "is never stopped, and processes it leaves behind when it exits are not killed" stop
          )
          ++ optional (startLimit != { }) (a "start-limit" "is restarted without a start rate limit" startLimit);
        carried = {
          inherit name type;
          uid = userCfg.uid;
          gid = groupCfg.gid;
          groups = map (g: g.gid) extraGroups;
          # Start order among appliance services, from After= and Before=.
          after = unique (
            builtins.filter (u: elem u applianceUnits) unit.after
            ++ map (o: "${o}.service") (
              builtins.filter (
                o: o != name && elem "${name}.service" (config.systemd.services.${o}.before or [ ])
              ) cfg.services
            )
          );
          description = unit.description;
          user = {
            name = user;
            inherit group;
            home = strip userCfg.home;
            shell = strip (
              if userCfg.shell ? shellPath then
                "${userCfg.shell}${userCfg.shell.shellPath}"
              else
                toString userCfg.shell
            );
          };
          explicitUser = sc ? User;
          environment = filterAttrs (k: v: !(elem k profileEnv) && v != null) unit.environment;
          serviceConfig = filterAttrs (k: _: isCarriedKey k) sc;
        };
      };

  services = map service cfg.services;

  interfaces = lib.concatLists (
    lib.mapAttrsToList (
      ifname: i:
      map (a: {
        name = ifname;
        inherit (a) address prefixLength;
      }) i.ipv4.addresses
    ) config.networking.interfaces
  );

  otherUnits = builtins.filter (n: !(elem n cfg.services)) (
    attrNames (
      filterAttrs (_: u: u.enable && (u.wantedBy != [ ] || u.requiredBy != [ ])) config.systemd.services
    )
  );

  systemAssumptions = [
    {
      id = "services";
      statement =
        "The appliance is exactly nixamura.services. They do not depend on any other "
        + "unit of the NixOS system: ${concatStringsSep ", " otherUnits}.";
      source = "nixamura.services; evaluated systemd.services";
      guard = "none";
    }
    {
      id = "system-options";
      statement =
        "Nothing configured outside those services affects them: /etc files, sysctls, "
        + "tmpfiles rules, extra mounts, PAM and security wrappers are not carried.";
      source = "the rest of the NixOS configuration";
      guard = "none";
    }
    {
      id = "name-service";
      statement =
        "Users, groups and host names resolve from generated /etc files only; "
        + "there is no DNS resolver and no name service daemon.";
      source = "generator";
      guard = "none";
    }
    {
      id = "locale-and-time-zone";
      statement = "Services run in the C locale and UTC; no locale archive or tzdata is in the image.";
      source = "generator";
      guard = "none";
    }
    {
      id = "logging";
      statement = "Service stdout and stderr go to the kernel console, not to journald.";
      source = "generator";
      guard = "none";
    }
  ]
  ++ optional config.networking.firewall.enable {
    id = "firewall";
    statement =
      "The NixOS firewall is not carried. Only the appliance's own sockets listen, so open "
      + "ports are the same, but a closed port answers with a reset instead of dropping the packet.";
    source = "networking.firewall";
    guard = "none yet; planned: compile the ruleset into the image";
  };

  assumptions = systemAssumptions ++ concatMap (s: s.assumptions) services;
  unacknowledged = builtins.filter (a: !(elem a.id cfg.assume)) assumptions;
  stale = builtins.filter (id: !(elem id (map (a: a.id) assumptions))) cfg.assume;

  problems =
    optional (cfg.services == [ ]) "nixamura.services is empty"
    ++ optional (pkgs.config.allowNonSource or true) (
      "packages may be prebuilt binaries; set nixpkgs.config.allowNonSource = false"
    )
    ++ optional config.networking.useDHCP "networking.useDHCP must be false; addresses are static facts"
    ++ optional (
      builtins.length interfaces != 1
    ) "exactly one interface with one static IPv4 address is supported"
    ++ optional (config.networking.defaultGateway == null) "networking.defaultGateway must be set"
    ++ concatMap (s: s.problems) services
    ++ map (id: "nixamura.assume lists '${id}', which does not apply to this configuration") stale
    ++ optionals (unacknowledged != [ ]) [
      (
        "the image relies on assumptions that are neither derived nor guarded. "
        + "Acknowledge each by adding its id to nixamura.assume, or change the configuration:\n"
        + concatStringsSep "\n" (map (a: "    \"${a.id}\"  # ${a.statement}") unacknowledged)
      )
    ];
in
if problems != [ ] then
  throw "nixamura cannot specialize this configuration:\n${
    concatStringsSep "\n" (map (m: "  - ${m}") problems)
  }"
else
  {
    schema = "nixamura.closure/v2";
    system = pkgs.stdenv.hostPlatform.system;
    inherit (cfg) platform;
    hostName = config.networking.hostName;
    kernelParams = config.boot.kernelParams;
    network = {
      interface = builtins.head interfaces;
      defaultGateway = config.networking.defaultGateway.address;
      ipv6 = config.networking.enableIPv6;
    };
    services = map (s: s.carried) services;
    # Recorded for the manifest only: no string context, so nothing here pulls
    # store paths into the image.
    assumptions = stripDeep assumptions;
  }
