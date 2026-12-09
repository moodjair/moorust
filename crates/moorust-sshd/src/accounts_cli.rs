//! `adduser` and `deluser`.

use moorust_users::{add, remove, set_admin};

pub fn run_adduser(args: &[String]) -> i32 {
    let (flags, names): (Vec<&String>, Vec<&String>) = args.iter().partition(|a| *a == "--admin");
    let [name] = names[..] else {
        eprintln!("usage: adduser [--admin] NAME   (then set its password with: passwd NAME)");
        return 1;
    };
    match add(name).and_then(|u| set_admin(&u.name, !flags.is_empty()).map(|()| u)) {
        Ok(u) => {
            println!("adduser: {} created (uid {}, home {}); set a password with: passwd {}", u.name, u.uid, u.home, u.name);
            0
        }
        Err(e) => {
            eprintln!("adduser: {}", e);
            1
        }
    }
}

pub fn run_deluser(args: &[String]) -> i32 {
    let (purge, names): (Vec<&String>, Vec<&String>) = args.iter().partition(|a| *a == "--remove-home");
    let [name] = names[..] else {
        eprintln!("usage: deluser [--remove-home] NAME");
        return 1;
    };
    match remove(name, !purge.is_empty()) {
        Ok(()) => {
            println!("deluser: {} removed", name);
            0
        }
        Err(e) => {
            eprintln!("deluser: {}", e);
            1
        }
    }
}
