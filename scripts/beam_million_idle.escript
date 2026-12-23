#!/usr/bin/env escript
%%! +P 2097152 +Q 2097152 +S 2:2
-mode(compile).

%% Idle-process memory probe paired with Wings `scheduler_sparse`.
%% Usage: escript beam_million_idle.escript ACTORS
%% Prints one JSON object: the BEAM memory delta for ACTORS idle processes.

main(Arguments) ->
    try
        Count = count(Arguments),
        erlang:garbage_collect(),
        TotalBefore = erlang:memory(total),
        ProcessBefore = erlang:memory(processes),
        Pids = [spawn(fun() -> receive stop -> ok end end) || _ <- lists:seq(1, Count)],
        erlang:garbage_collect(),
        Total = erlang:memory(total) - TotalBefore,
        Process = erlang:memory(processes) - ProcessBefore,
        io:format("{\"actors\": ~p, \"total_bytes\": ~p, \"process_bytes\": ~p, "
                  "\"total_bytes_per_actor\": ~p, \"process_bytes_per_actor\": ~p}~n",
                  [Count, Total, Process, Total div Count, Process div Count]),
        [Pid ! stop || Pid <- Pids],
        halt(0)
    catch
        throw:invalid ->
            io:format("{\"status\": \"invalid\"}~n"),
            halt(2);
        _:_ ->
            io:format("{\"status\": \"oracle_error\"}~n"),
            halt(3)
    end.

count([Text]) ->
    Digits = lists:all(fun(Digit) -> Digit >= $0 andalso Digit =< $9 end, Text),
    if
        Text =/= [], Digits ->
            Value = list_to_integer(Text),
            if Value >= 1 andalso Value =< 2000000 -> Value; true -> throw(invalid) end;
        true ->
            throw(invalid)
    end;
count(_) ->
    throw(invalid).
