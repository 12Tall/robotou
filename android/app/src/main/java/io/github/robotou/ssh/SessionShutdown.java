package io.github.robotou.ssh;

import com.jcraft.jsch.Session;
import java.io.IOException;

/** Exact server identity only. A local alias is never part of the command. */
final class SessionShutdown {
    final String name;
    private final boolean robotou;

    SessionShutdown(String mode,String id,String remote){
        if(!id.matches("[a-f0-9]{32}"))throw new IllegalArgumentException("id");
        robotou=mode.equals("robotou");
        if(robotou){
            if(!RobotouServer.valid(remote))throw new IllegalArgumentException("remote");
            name=remote;
        }else if(mode.equals("tmux"))name="robotou-"+id;
        else throw new IllegalArgumentException("mode");
    }

    String command(){
        if(!robotou)return "exec tmux kill-session -t ="+name;
        return RobotouServer.FIND+"exec \"$r\" server kill '"+name+"'";
    }

    void execute(Session session) throws Exception {
        RobotouServer.execute(session,command(),null,12);
        if(!robotou)return; // tmux kill-session exits after removing the session.
        // robotou acknowledges the kill request before the PTY has necessarily exited.
        // Poll the list, never repeat a kill against a possibly reused name.
        for(int i=0;i<6;i++){
            if(i>0)Thread.sleep(i*120L);
            String listing=RobotouServer.execute(session,RobotouServer.LIST,null,5);
            if(!present(listing))return;
        }
        throw new IOException("session still listed");
    }

    boolean present(String listing) throws IOException {
        for(String line:listing.split("\n")){
            if(line.trim().isEmpty())continue;
            String[] fields=line.split("\t",5);
            if(fields.length!=5||!fields[0].matches("[0-9]+")||!fields[1].matches("[0-9]+"))
                throw new IOException("unrecognized session list");
            if(name.equals(fields[3]))return true;
        }
        return false;
    }
}
