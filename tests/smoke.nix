# Stock NixOS service modules, each enabled the way its documentation says
# and nothing more. The smoke test boots each image and requires a
# protocol-level answer from the service.
#
#   port   guest port forwarded to the test
#   probe  what tests/probe.py sends and expects
#   udp    forward UDP instead of TCP
#   memory guest memory in MiB, where the default 2048 is not enough
#   linked the programs to link into the kernel, where the closure has more
#          than a build machine can put through one link
{
  openssh = {
    roots = [ "sshd" ];
    module = {
      services.openssh.enable = true;
    };
    port = 22;
    probe = "banner:SSH-2.0";
  };
  caddy = {
    module = {
      services.caddy.enable = true;
      services.caddy.virtualHosts.":80".extraConfig = ''respond "residual"'';
    };
    port = 80;
    probe = "http:/";
  };
  haproxy = {
    module = {
      services.haproxy.enable = true;
      services.haproxy.config = ''
        defaults
          mode http
          timeout connect 5s
          timeout client 5s
          timeout server 5s
        frontend web
          bind :80
          http-request return status 200 content-type text/plain string residual
      '';
    };
    port = 80;
    probe = "http:/";
  };
  lighttpd = {
    module = {
      services.lighttpd.enable = true;
    };
    port = 80;
    probe = "http:/";
  };
  vsftpd = {
    module = {
      services.vsftpd.enable = true;
      # With neither local nor anonymous logins it greets with an error.
      services.vsftpd.localUsers = true;
    };
    port = 21;
    probe = "banner:220";
  };
  # RootDirectory= with bind mounts. Asked for a web page, tor's SOCKS port
  # answers in HTTP that it is not an HTTP proxy.
  tor = {
    module = {
      services.tor.enable = true;
      services.tor.client.enable = true;
      services.tor.settings.SOCKSPort = [
        {
          addr = "0.0.0.0";
          port = 9060;
        }
      ];
    };
    port = 9060;
    probe = "http:/";
  };
  # Type=dbus, without a bus.
  dnsmasq = {
    module = {
      services.dnsmasq.enable = true;
      services.dnsmasq.resolveLocalQueries = false;
      services.dnsmasq.settings.address = "/residual.test/192.0.2.7";
    };
    port = 53;
    probe = "dns:residual.test";
  };
  memcached = {
    module = {
      services.memcached.enable = true;
      services.memcached.listen = "0.0.0.0";
    };
    port = 11211;
    probe = "send:version\\r\\n:VERSION";
  };
  unbound = {
    module = {
      services.unbound.enable = true;
      services.unbound.settings.server = {
        interface = [ "0.0.0.0" ];
        access-control = [ "0.0.0.0/0 allow" ];
      };
    };
    port = 53;
    probe = "dns:localhost";
  };
  coredns = {
    module = {
      services.coredns.enable = true;
      services.coredns.config = ''
        . {
          whoami
        }
      '';
    };
    port = 53;
    probe = "dns:example.org";
  };
  frr = {
    linked = { pkgs, ... }: [ "${pkgs.frr}/libexec/frr/zebra" ];
    module = {
      # 137 programs, which bind the C library 27 ways.
      nixamura.lateBinding = true;
      services.frr.bgpd.enable = true;
      services.frr.zebra.options = [
        "-A 0.0.0.0"
        "-s 90000000"
      ];
    };
    port = 2601;
    # With no password set zebra says so on its terminal port and hangs up.
    probe = "banner:Vty password is not set";
  };
  knot = {
    module = {
      services.knot.enable = true;
      services.knot.settings.server.listen = "0.0.0.0@53";
    };
    port = 53;
    probe = "dns:example.org";
  };
  chrony = {
    roots = [ "chronyd" ];
    module = {
      services.chrony.enable = true;
      services.chrony.extraConfig = ''
        allow all
        local stratum 10
      '';
    };
    port = 123;
    udp = true;
    probe = "ntp";
  };
  mosquitto = {
    module = {
      services.mosquitto.enable = true;
      services.mosquitto.listeners = [
        {
          acl = [ "pattern readwrite #" ];
          omitPasswordAuth = true;
          settings.allow_anonymous = true;
        }
      ];
    };
    port = 1883;
    probe = "mqtt";
  };
  nats = {
    module = {
      services.nats.enable = true;
    };
    port = 4222;
    probe = "banner:INFO";
  };
  etcd = {
    module = {
      services.etcd.enable = true;
      services.etcd.listenClientUrls = [ "http://0.0.0.0:2379" ];
      services.etcd.advertiseClientUrls = [ "http://10.0.2.15:2379" ];
    };
    port = 2379;
    probe = "http:/version";
  };
  minio = {
    module = {
      services.minio.enable = true;
    };
    port = 9000;
    probe = "http:/minio/health/live";
  };
  # Does not compile against nixpkgs' boost with clang. Either nixpkgs'
  # own build is carried as machine code (smoke-source-gnu-stock), or
  # boost is corrected and kea is compiled from source
  # (smoke-source-gnu-fixed, nix/nixpkgs-fixes.nix).
  kea = {
    roots = [ "kea-ctrl-agent" ];
    stock = [ "kea" ];
    module = {
      services.kea.ctrl-agent.enable = true;
      services.kea.ctrl-agent.settings = {
        http-host = "0.0.0.0";
        http-port = 8000;
      };
    };
    port = 8000;
    probe = "http:/";
  };

  # Stops in its bundled fmt 11.0 with clang. As kea: carried as nixpkgs'
  # machine code (smoke-source-gnu-stock), or compiled from source against
  # nixpkgs' fmt (smoke-source-gnu-fixed).
  rspamd = {
    stock = [ "rspamd" ];
    module = {
      services.rspamd.enable = true;
      services.rspamd.workers.controller.bindSockets = [ "*:11334" ];
    };
    port = 11334;
    probe = "http:/";
  };

  # From source, Qt 5 and Mesa's OpenGL libraries with it. It is in this
  # set for the one program of its closure that has no bitcode: the unit's
  # start script runs envsubst, which is written in Go.
  # Bound late: its 706 files come to 2,820 copies bound early, and the
  # kernel's link of those was killed for memory on a 15 GB machine.
  murmur = {
    stock = [ ];
    module = {
      services.murmur.enable = true;
      nixamura.lateBinding = true;
    };
    port = 64738;
    probe = "tls";
    # (Qt and Mesa come with it: a 500 MB image.)
    memory = 8192;
  };

  # (From source on glibc since the set's rule for -Werror; on musl it has
  # not been tried.)
  transmission = {
    module =
      { pkgs, ... }:
      {
        services.transmission.enable = true;
        services.transmission.package = pkgs.transmission_4;
        services.transmission.settings.rpc-bind-address = "0.0.0.0";
        services.transmission.settings.rpc-whitelist-enabled = false;
      };
    port = 9091;
    probe = "http:/transmission/web/";
  };

  samba = {
    roots = [ "samba-smbd" ];
    linked = { config, ... }: [ "${config.services.samba.package}/bin/smbd" ];
    module = {
      # 381 programs.
      nixamura.lateBinding = true;
      services.samba.enable = true;
      services.samba.nmbd.enable = false;
      services.samba.winbindd.enable = false;
    };
    port = 445;
    probe = "smb";
    memory = 4096;
  };

  mariadb = {
    roots = [ "mysql" ];
    linked = { config, ... }: [ "${config.services.mysql.package}/bin/mariadbd" ];
    module =
      { pkgs, ... }:
      {
        services.mysql.enable = true;
        services.mysql.package = pkgs.mariadb;
        services.mysql.settings.mysqld.bind-address = "0.0.0.0";
      };
    port = 3306;
    probe = "banner:MariaDB";
    # State lives in memory, and InnoDB preallocates its files.
    memory = 4096;
  };
  prometheus = {
    module = {
      services.prometheus.enable = true;
    };
    port = 9090;
    probe = "http:/-/ready";
  };
  grafana = {
    module = {
      services.grafana.enable = true;
      services.grafana.settings.server.http_addr = "0.0.0.0";
    };
    port = 3000;
    probe = "http:/api/health";
  };
  gitea = {
    module = {
      services.gitea.enable = true;
    };
    port = 3000;
    probe = "http:/api/healthz";
  };
  ntfy-sh = {
    module = {
      services.ntfy-sh.enable = true;
      services.ntfy-sh.settings = {
        base-url = "http://10.0.2.15";
        listen-http = ":2586";
      };
    };
    port = 2586;
    probe = "http:/v1/health";
  };
}
