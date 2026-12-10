# Configuration extractor.
#
# Reads an evaluated NixOS configuration and returns the static facts the
# generator needs, as a plain attribute set that serializes to JSON
# (schema nixamura.closure/v1).
#
# Two rules keep this honest:
#
#  * Strict by default. A unit setting the generator does not understand is an
#    evaluation error, never a silent drop. Settings that are understood but
#    deliberately not carried are returned under `notCarried`, so they end up
#    in the image manifest.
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
    "User"
    "Group"
    "Restart"
    "RestartSec"
    "UMask"
    "AmbientCapabilities"
    "CapabilityBoundingSet"
    "NoNewPrivileges"
    "RuntimeDirectory"
    "RuntimeDirectoryMode"
    "LogsDirectory"
    "LogsDirectoryMode"
    "CacheDirectory"
    "CacheDirectoryMode"
    "StateDirectory"
    "StateDirectoryMode"
  ];

  # Sandboxing settings. They restrict what a service may do; a service that
  # stays inside its sandbox behaves the same without it. Not enforced yet.
  isSandboxKey =
    k:
    hasPrefix "Protect" k
    || hasPrefix "Private" k
    || hasPrefix "Restrict" k
    || elem k [
      "SystemCallFilter"
      "SystemCallArchitectures"
      "LockPersonality"
      "MemoryDenyWriteExecute"
      "RemoveIPC"
      "ProcSubset"
    ];

  # Lifecycle hooks with no meaning in an image whose configuration cannot
  # change after the build.
  isLifecycleKey = k: elem k [ "ExecReload" ];

  # Units outside the appliance that a service may order itself after. Each is
  # satisfied by construction: the residual init mounts filesystems and the
  # kernel configures the network before any service starts.
  satisfiedUnits = [
    "basic.target"
    "local-fs.target"
    "network.target"
    "network-online.target"
    "sysinit.target"
    "system.slice"
    "systemd-journald.socket"
    "-.mount"
  ];

  # NixOS puts these on every unit's PATH whether it asked or not. They belong
  # to the general-purpose system, so the image does not carry them; anything
  # else on a unit's `path` was asked for and is not supported yet.
  defaultPathNames = [
    "coreutils"
    "findutils"
    "gnugrep"
    "gnused"
    "systemd"
  ];

  unitName = n: "${n}.service";
  applianceUnits = map unitName cfg.services;

  fail = svc: msg: throw "nixamura: service '${svc}': ${msg}";

  service =
    name:
    let
      unit = config.systemd.services.${name} or (throw "nixamura: no such systemd service '${name}'");
      sc = unit.serviceConfig;
      unknown = builtins.filter (k: !(elem k carriedKeys || isSandboxKey k || isLifecycleKey k)) (
        attrNames sc
      );

      extraPath = builtins.filter (p: !(elem (lib.getName p) defaultPathNames)) unit.path;

      requireEmpty =
        what: v:
        if v == [ ] then null else fail name "${what} = [ ${concatStringsSep " " v} ] is not supported";

      after = builtins.filter (u: elem u applianceUnits) unit.after;
      afterOutside = subtractLists (applianceUnits ++ satisfiedUnits) unit.after;

      user = sc.User or "root";
      userCfg = config.users.users.${user} or (fail name "User=${user} is not declared in users.users");
      group = sc.Group or userCfg.group;
      groupCfg =
        config.users.groups.${group} or (fail name "Group=${group} is not declared in users.groups");
      uid =
        if userCfg.uid == null then
          fail name "user '${user}' has no static uid; set users.users.${user}.uid"
        else
          userCfg.uid;
      gid =
        if groupCfg.gid == null then
          fail name "group '${group}' has no static gid; set users.groups.${group}.gid"
        else
          groupCfg.gid;

      # NixOS adds PATH, LOCALE_ARCHIVE and TZDIR to every unit. They point at
      # the general-purpose system profile, which the image does not contain.
      injectedEnv = [
        "PATH"
        "LOCALE_ARCHIVE"
        "TZDIR"
      ];
      env = filterAttrs (k: v: !(elem k injectedEnv) && v != null) unit.environment;
      droppedEnv = filterAttrs (k: v: elem k injectedEnv && v != null) unit.environment;
    in
    assert
      unknown == [ ] || fail name "unsupported serviceConfig keys: ${concatStringsSep ", " unknown}";
    assert
      afterOutside == [ ]
      || fail name "ordered after units outside the appliance: ${concatStringsSep ", " afterOutside}";
    assert
      extraPath == [ ]
      || fail name "systemd `path` entries are not supported: ${concatStringsSep ", " (map lib.getName extraPath)}";
    assert requireEmpty "requires" unit.requires == null;
    assert requireEmpty "bindsTo" unit.bindsTo == null;
    assert requireEmpty "partOf" unit.partOf == null;
    assert requireEmpty "conflicts" unit.conflicts == null;
    assert requireEmpty "onFailure" unit.onFailure == null;
    {
      carried = {
        inherit
          name
          after
          uid
          gid
          ;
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
        environment = env;
        serviceConfig = filterAttrs (k: _: elem k carriedKeys) sc;
      };
      notCarried = {
        sandboxing = stripDeep (filterAttrs (k: _: isSandboxKey k) sc);
        lifecycle = stripDeep (filterAttrs (k: _: isLifecycleKey k) sc);
        environment = stripDeep droppedEnv;
        startLimit = stripDeep (filterAttrs (k: _: hasPrefix "StartLimit" k) (unit.unitConfig // { }));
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
in
assert
  !config.networking.useDHCP
  || throw "nixamura: networking.useDHCP must be false; addresses are static facts";
assert
  builtins.length interfaces == 1
  || throw "nixamura: exactly one interface with one static IPv4 address is supported";
assert
  config.networking.defaultGateway != null || throw "nixamura: networking.defaultGateway must be set";
{
  schema = "nixamura.closure/v1";
  system = pkgs.stdenv.hostPlatform.system;
  inherit (cfg) platform;
  hostName = config.networking.hostName;
  network = {
    interface = builtins.head interfaces;
    defaultGateway = config.networking.defaultGateway.address;
    ipv6 = config.networking.enableIPv6;
  };
  services = map (s: s.carried) services;
  notCarried = {
    services = lib.listToAttrs (
      map (s: {
        name = s.carried.name;
        value = s.notCarried;
      }) services
    );
    units = otherUnits;
    firewall = {
      enable = config.networking.firewall.enable;
      allowedTCPPorts = config.networking.firewall.allowedTCPPorts;
      allowedUDPPorts = config.networking.firewall.allowedUDPPorts;
    };
  };
}
